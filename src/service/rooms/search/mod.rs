use std::{borrow::Cow, sync::Arc};

use futures::{Stream, StreamExt};
use ruma::{
	CanonicalJsonObject, CanonicalJsonValue, RoomId,
	api::client::search::search_events::v3::Criteria,
	events::{TimelineEventType, room::topic::RoomTopicEventContent},
	serde::Raw,
};
use serde::Deserialize;
use serde_json::value::RawValue as RawJsonValue;
use tuwunel_core::{
	Result, implement,
	smallvec::SmallVec,
	trace,
	utils::{
		IterStream, ReadyExt, set,
		stream::{TryIgnore, WidebandExt},
	},
};
use tuwunel_database::{Map, Txn, keyval::Val};
use tuwunel_matrix::{
	PduCount, Requester,
	event::{Event, Matches},
};

use crate::rooms::{
	short::ShortRoomId,
	state_accessor::plain_text_topic,
	timeline::{PduId, RawPduId},
};

#[cfg(test)]
mod tests;

pub struct Service {
	db: Data,
	services: Arc<crate::services::OnceServices>,
}

struct Data {
	tokenids: Arc<Map>,
}

/// A message's `body`, as the index reads it.
///
/// The text is borrowed from the event's JSON unless it holds an escape. A
/// missing `body` reads as empty, so a redacted message decodes and gives no
/// text instead of failing.
#[derive(Deserialize)]
struct Body<'a> {
	#[serde(borrow, default)]
	body: Cow<'a, str>,
}

/// One room's full-text search, as one requester runs it.
///
/// Visibility is judged per requester, so `search_pdus` serves no hit to a
/// query without one; `before` pages back through the hits.
#[derive(Clone, Debug)]
pub struct RoomQuery<'a> {
	/// Room whose events are searched.
	pub room_id: &'a RoomId,

	/// Requester, who sees only the hits visible to it and keeps the unsigned
	/// fields private to its own events.
	pub requester: Option<Requester<'a>>,

	/// Search term and event filter.
	pub criteria: &'a Criteria,

	/// Most hits the returned page holds.
	pub limit: usize,

	/// Exclusive upper count bound for the returned page.
	pub before: Option<PduCount>,
}

type TokenId = SmallVec<[u8; TOKEN_ID_CAPACITY]>;

const TOKEN_ID_CAPACITY: usize =
	size_of::<ShortRoomId>() + WORD_MAX_LEN + 1 + size_of::<RawPduId>();

const WORD_MAX_LEN: usize = 50;

impl crate::Service for Service {
	fn build(args: &crate::Args<'_>) -> Result<Arc<Self>> {
		Ok(Arc::new(Self {
			db: Data { tokenids: args.db["tokenids"].clone() },
			services: args.services.clone(),
		}))
	}

	fn name(&self) -> &str { crate::service::make_name(std::module_path!()) }
}

/// Stages the index rows the words of `text` give the event at `pdu_id`.
///
/// The rows commit with the transaction they join; `text` is the event's
/// [`indexed_text`].
#[implement(Service)]
pub fn stage_index(&self, txn: &mut Txn, pdu_id: &RawPduId, text: &str) {
	tokenids(pdu_id, text).for_each(|tokenid| txn.insert_raw(&self.db.tokenids, tokenid, []));
}

/// Stages the deletes of the index rows the words of `text` gave the event at
/// `pdu_id`.
///
/// The deletes are blind, so the rows need not exist; `text` must be the one
/// the event was indexed by, or some rows survive.
#[implement(Service)]
pub fn stage_deindex(&self, txn: &mut Txn, pdu_id: &RawPduId, text: &str) {
	tokenids(pdu_id, text).for_each(|tokenid| txn.del_raw(&self.db.tokenids, tokenid));
}

/// Returns whether events of `kind` have indexed text: messages and topics.
///
/// The kind alone decides, so a writer stages an event's index work without
/// decoding its content; the run that indexes it decodes the content and finds
/// whether there is any text.
#[must_use]
pub(crate) fn indexes(kind: &TimelineEventType) -> bool {
	matches!(kind, TimelineEventType::RoomMessage | TimelineEventType::RoomTopic)
}

/// Returns the text an event is indexed by, decoded from its `content`.
///
/// Messages give their `body`, borrowed unless it holds an escape, and topics
/// their plain-text rendering. Unsupported kinds, malformed content, and
/// messages with missing or empty bodies yield no text. The index and every
/// deindex take an event's words from here or from [`stored_indexed_text`];
/// the two must give the same text for an event, so a deindex deletes exactly
/// the keys its index wrote.
pub(crate) fn indexed_text<'a>(
	kind: &TimelineEventType,
	content: &'a RawJsonValue,
) -> Option<Cow<'a, str>> {
	match kind {
		| TimelineEventType::RoomMessage => Body::deserialize(content)
			.ok()
			.map(|Body { body }| body)
			.filter(|body| !body.is_empty()),
		| TimelineEventType::RoomTopic => RoomTopicEventContent::deserialize(content)
			.ok()
			.and_then(plain_text_topic)
			.map(Cow::Owned),
		| _ => None,
	}
}

/// Returns the text an event is indexed by, read from its stored JSON.
///
/// It gives what [`indexed_text`] gives for the event's kind and content.
/// Object-shaped messages borrow `body` in place; other message shapes and
/// topics use [`indexed_text`].
pub(crate) fn stored_indexed_text(event: &CanonicalJsonObject) -> Option<Cow<'_, str>> {
	let kind = event
		.get("type")
		.and_then(CanonicalJsonValue::as_str)?;

	let content = event.get("content")?;

	match kind {
		| "m.room.message" => {
			let Some(object) = content.as_object() else {
				return decoded_text(&TimelineEventType::RoomMessage, content);
			};

			object
				.get("body")?
				.as_str()
				.filter(|body| !body.is_empty())
				.map(Cow::Borrowed)
		},
		| "m.room.topic" => decoded_text(&TimelineEventType::RoomTopic, content),
		| _ => None,
	}
}

fn decoded_text(
	kind: &TimelineEventType,
	content: &CanonicalJsonValue,
) -> Option<Cow<'static, str>> {
	let content = Raw::<CanonicalJsonValue>::new(content).ok()?;

	indexed_text(kind, content.json())
		.map(Cow::into_owned)
		.map(Cow::Owned)
}

/// Searches a room and returns its total hit count and a page of counted events.
///
/// The total is computed before the cursor and event filters. The stream yields
/// visible matches in descending count order, up to the requested room limit.
/// Each gains its current age, and loses the fields private to its sender unless
/// the requester is that sender.
#[implement(Service)]
pub async fn search_pdus<'a>(
	&'a self,
	query: &'a RoomQuery<'a>,
) -> Result<(usize, impl Stream<Item = (PduCount, impl Event + use<>)> + Send + '_)> {
	let pdu_ids: Vec<_> = self.search_pdu_ids(query).await?.collect().await;

	let filter = &query.criteria.filter;
	let count = pdu_ids.len();
	let pdus = pdu_ids
		.into_iter()
		.stream()
		.ready_filter(|id| {
			query
				.before
				.is_none_or(|before| id.pdu_count().lt(&before))
		})
		.wide_filter_map(async |result_pdu_id: RawPduId| {
			self.services
				.timeline
				.get_pdu_from_id(&result_pdu_id)
				.await
				.ok()
				.map(|pdu| (result_pdu_id.pdu_count(), pdu))
		})
		.ready_filter(|(_, pdu)| !pdu.is_redacted())
		.ready_filter(move |(_, pdu)| filter.matches(pdu))
		.wide_filter_map(async |(count, pdu)| {
			self.services
				.state_accessor
				.user_can_see_event(query.requester?.user_id, &pdu)
				.await
				.then_some((count, pdu))
		})
		.map(|(count, pdu)| (count, pdu.served_to(query.requester)))
		.take(query.limit);

	Ok((count, pdus))
}

// result is modeled as a stream such that callers don't have to be refactored
// though an additional async/wrap still exists for now
#[implement(Service)]
pub async fn search_pdu_ids(
	&self,
	query: &RoomQuery<'_>,
) -> Result<impl Stream<Item = RawPduId> + Send + '_ + use<'_>> {
	let shortroomid = self
		.services
		.short
		.get_shortroomid(query.room_id)
		.await?;

	let pdu_ids = self
		.search_pdu_ids_query_room(query, shortroomid)
		.await;

	let iters = pdu_ids.into_iter().map(IntoIterator::into_iter);

	Ok(set::intersection(iters).stream())
}

#[implement(Service)]
async fn search_pdu_ids_query_room(
	&self,
	query: &RoomQuery<'_>,
	shortroomid: ShortRoomId,
) -> Vec<Vec<RawPduId>> {
	tokenize(&query.criteria.search_term)
		.stream()
		.wide_then(async |word| {
			self.search_pdu_ids_query_words(shortroomid, &word)
				.collect::<Vec<_>>()
				.await
		})
		.collect::<Vec<_>>()
		.await
}

/// Iterate over PduId's containing a word
#[implement(Service)]
fn search_pdu_ids_query_words<'a>(
	&'a self,
	shortroomid: ShortRoomId,
	word: &'a str,
) -> impl Stream<Item = RawPduId> + Send + '_ {
	self.search_pdu_ids_query_word(shortroomid, word)
		.map(move |key| -> RawPduId {
			let key = &key[prefix_len(word)..];
			key.into()
		})
}

/// Iterate over raw database results for a word
#[implement(Service)]
fn search_pdu_ids_query_word(
	&self,
	shortroomid: ShortRoomId,
	word: &str,
) -> impl Stream<Item = Val<'_>> + Send + '_ + use<'_> {
	// rustc says const'ing this not yet stable
	let end_id: RawPduId = PduId { shortroomid, count: PduCount::max() }.into();

	// Newest pdus first
	let end = make_tokenid(shortroomid, word, &end_id);
	let prefix = make_prefix(shortroomid, word);
	self.db
		.tokenids
		.rev_raw_keys_from(&end)
		.ignore_err()
		.ready_take_while(move |key| key.starts_with(&prefix))
}

#[implement(Service)]
pub async fn delete_all_search_tokenids_for_room(&self, room_id: &RoomId) -> Result {
	let Ok(shortroomid) = self.services.short.get_shortroomid(room_id).await else {
		return Ok(());
	};

	let txn = self
		.db
		.tokenids
		.keys_prefix_raw(&shortroomid)
		.ignore_err()
		.ready_fold(self.services.db.txn(), |mut txn, key| {
			trace!("Removing key: {key:?}");
			txn.del_raw(&self.db.tokenids, key);
			txn
		})
		.await;

	txn.execute();

	Ok(())
}

fn tokenids<'a>(pdu_id: &'a RawPduId, text: &'a str) -> impl Iterator<Item = TokenId> + 'a {
	let shortroomid = ShortRoomId::from_be_bytes(pdu_id.shortroomid());

	tokenize(text).map(move |word| make_tokenid(shortroomid, &word, pdu_id))
}

/// Splits a string into tokens used as keys in the search inverted index
///
/// This may be used to tokenize both message bodies (for indexing) or search
/// queries (for querying).
fn tokenize(body: &str) -> impl Iterator<Item = String> + Send + '_ {
	body.split_terminator(|c: char| !c.is_alphanumeric())
		.filter(|s| !s.is_empty())
		.filter(|word| word.len() <= WORD_MAX_LEN)
		.map(str::to_lowercase)
}

fn make_tokenid(shortroomid: ShortRoomId, word: &str, pdu_id: &RawPduId) -> TokenId {
	let mut key = make_prefix(shortroomid, word);
	key.extend_from_slice(pdu_id.as_ref());
	key
}

fn make_prefix(shortroomid: ShortRoomId, word: &str) -> TokenId {
	let mut key = TokenId::new();
	key.extend_from_slice(&shortroomid.to_be_bytes());
	key.extend_from_slice(word.as_bytes());
	key.push(tuwunel_database::SEP);
	key
}

fn prefix_len(word: &str) -> usize {
	size_of::<ShortRoomId>()
		.saturating_add(word.len())
		.saturating_add(1)
}
