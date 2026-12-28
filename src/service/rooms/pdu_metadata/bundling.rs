use std::convert::identity;

use futures::{Stream, StreamExt, TryFutureExt, TryStreamExt};
use ruma::{
	OwnedEventId, UserId,
	events::{
		TimelineEventType, ignored_user_list::IgnoredUserListEventContent, relation::RelationType,
	},
};
use serde::Deserialize;
use serde_json::value::RawValue as RawJsonValue;
use tuwunel_core::{
	Result,
	arrayvec::ArrayVec,
	boxed, implement,
	result::LogErr,
	utils::{
		BoolExt, FutureBoolExt,
		json::object_from_str,
		stream::{ReadyExt, TryIgnore},
		u64_from_u8,
	},
};
use tuwunel_matrix::{Event, Pdu, PduId, RawPduId, Requester};

use super::{
	Service, declared, is_ignored_event,
	typed_relations::{CHILD_COUNT_OFFSET, KEY_LEN, PREFIX_LEN, Tag, key_child, prefix},
};
use crate::users::is_ignored;

type Seek = ArrayVec<u8, KEY_LEN>;

/// The newest edit of an event and the IDs of its references.
type Children = (Option<Pdu>, Vec<OwnedEventId>);

/// How much of a room's timeline a sync response holds.
///
/// Its variants follow the `limited` flag the response reports to the client.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Section {
	/// Every event since the client's position, an event's later edits and
	/// references among them.
	Complete,

	/// The timeline is reported as limited: events before it were left out, or the
	/// client has just joined the room.
	Limited,
}

#[derive(Deserialize)]
struct EditContent<'a> {
	#[serde(rename = "m.new_content", borrow)]
	new_content: Option<&'a RawJsonValue>,
}

/// Fold read-time bundled aggregations into a served event's `unsigned`,
/// per-requester.
///
/// MSC3440: the stored `m.thread` bundle is rebuilt for a
/// requester who ignores a participant or may not see its latest reply.
/// MSC3816: the bundle's shared `current_user_participated` is recomputed for
/// the requester. MSC3925:
/// when `bundle_edits` is enabled, the newest `m.replace` edit the requester may
/// see is folded in as the full replacement event, and the bundled thread
/// `latest_event` carries its own newest edit (MSC3856). MSC3267: when
/// `bundle_references` is enabled, the `m.reference` children the requester may
/// see are folded in as a `{ chunk: [{ event_id }] }` summary, on the event and
/// on the bundled thread `latest_event`; a state event, or an event with more
/// children than `reference_search_limit`, gets none. The thread presence gate
/// keeps the common no-bundle case to a substring scan; the edit and reference
/// folds are skipped unless enabled.
#[implement(Service)]
pub fn bundle_aggregations(
	&self,
	requester: Requester<'_>,
	pdu: Pdu,
) -> impl Future<Output = Pdu> + Send {
	self.bundle_section(requester, pdu, Section::Limited)
}

/// [`Service::bundle_aggregations`] for an event in a sync's timeline.
///
/// A complete section leaves out the edit and reference folds, on the event and
/// on its bundled thread `latest_event`. The client has those children as
/// events of the same section, and `/sync` bundles for a limited section alone
/// (MSC2675, MSC4186). The thread summary is folded in either way.
#[implement(Service)]
#[tracing::instrument(skip_all, level = "trace")]
pub async fn bundle_section(
	&self,
	requester: Requester<'_>,
	mut pdu: Pdu,
	section: Section,
) -> Pdu {
	// MSC4025: an erased sender's event serves as the pruned clone, and a
	// pruned event carries no aggregations.
	if let Some(pruned) = self
		.services
		.state_accessor
		.erased_view(requester.user_id, &pdu)
		.await
	{
		return pruned;
	}

	self.bundle_thread_for(requester, &mut pdu, section)
		.await;

	let children = section
		.eq(&Section::Limited)
		.then_async(|| self.children(requester, &pdu))
		.await
		.unwrap_or_default();

	apply_children(&mut pdu, children);

	pdu
}

/// Readies an event for a requester on a path that folds no aggregations.
///
/// MSC4025: when this requester must receive an erased sender's event pruned,
/// the pruned clone is served, as in [`Service::bundle_aggregations`], or the
/// pruning error is returned rather than the event served intact. Any other
/// event loses its stored aggregations, which copy replies the requester may
/// not see, and another sender's private fields.
#[implement(Service)]
pub async fn unbundled(&self, requester: Requester<'_>, pdu: Pdu) -> Result<Pdu> {
	self.services
		.state_accessor
		.try_erased_view(requester.user_id, &pdu)
		.await
		.map(|pruned| pruned.unwrap_or_else(|| pdu.served_unfolded_to(Some(requester))))
}

impl Section {
	/// The section whose `limited` flag a sync response reports as given.
	///
	/// Pass the flag as reported: a room just joined is limited even when all of
	/// its events fit.
	#[inline]
	#[must_use]
	pub const fn reported(limited: bool) -> Self {
		match limited {
			| true => Self::Limited,
			| false => Self::Complete,
		}
	}
}

#[implement(Service)]
#[tracing::instrument(skip_all, level = "trace")]
async fn bundle_thread_for(&self, requester: Requester<'_>, pdu: &mut Pdu, section: Section) {
	if pdu
		.has_thread_bundle()
		.log_err()
		.unwrap_or(true)
		.is_false()
	{
		return;
	}

	if pdu
		.thread_latest_event()
		.log_err()
		.ok()
		.flatten()
		.is_none()
		|| pdu
			.remove_thread_latest_transaction_id_unless_sender(requester.user_id)
			.log_err()
			.is_err()
	{
		drop_thread_bundle(pdu);
		return;
	}

	let view = self.thread_view(requester.user_id, pdu).await;

	if apply_thread_view(pdu, view).is_none() {
		return;
	}

	let own_latest = self.own_thread_latest(requester, pdu).await;

	if apply_own_thread_latest(pdu, own_latest).is_none() {
		return;
	}

	let participated = self
		.services
		.threads
		.user_participated(pdu.event_id(), requester.user_id)
		.await;

	let participation = pdu
		.set_thread_participated(participated)
		.log_err();

	if thread_result_or_drop(pdu, participation).is_none() {
		return;
	}

	self.erase_thread_latest(requester.user_id, pdu)
		.await;

	if section == Section::Complete {
		return;
	}

	let relations = self.services.server.config.rooms.relations;

	if relations.bundle_edits || relations.bundle_references {
		self.bundle_thread_latest(requester, pdu).await;
	}
}

/// The requester's view of the stored thread summary (MSC3440, MSC2675).
///
/// The stored `latest_event` and `count` cover every reply. A requester who
/// ignores a participant, or who may not see the latest reply, gets them
/// rebuilt from a bounded walk of the newest replies: the result is how many
/// replies the walk hid, and the newest reply they may see when the stored
/// latest is hidden. `None` drops the summary: no reply they may see is in
/// reach, or the summary or its root cannot be read.
#[implement(Service)]
// Unspanned: span frames on this path overflow the debug-build worker stack.
async fn thread_view(&self, sender_user: &UserId, pdu: &Pdu) -> Option<(usize, Option<Pdu>)> {
	let (latest_id, _) = pdu
		.thread_latest_event()
		.log_err()
		.ok()
		.flatten()?;

	let ignored = self
		.services
		.users
		.ignored_users(sender_user)
		.await;

	let ignored = ignored.as_ref();

	let latest_shown = match self.services.timeline.get_pdu(&latest_id).await {
		| Err(_) => false,
		| Ok(latest) => self.shown_to(sender_user, ignored, &latest).await,
	};

	let ignores_nobody = ignored.is_none_or(|list| list.ignored_users.is_empty());

	if latest_shown && ignores_nobody {
		return Some((0, None));
	}

	let root_id = self
		.services
		.timeline
		.get_pdu_id(pdu.event_id())
		.await
		.ok()?;

	if latest_shown && !self.ignores_participant(ignored, &root_id).await {
		return Some((0, None));
	}

	let (hidden, newest_shown) = self
		.walk_replies(sender_user, ignored, root_id)
		.await;

	match latest_shown {
		| true => Some((hidden, None)),
		| false => newest_shown.map(|reply| (hidden, Some(reply))),
	}
}

/// Applies a requester's view to the served thread summary.
///
/// An unchanged view serves the stored summary as is. Otherwise the swapped-in
/// reply, without the aggregations stored on it, becomes the latest event and
/// the count loses the hidden replies. The summary is dropped, never served
/// with a count alone, for no view, a missing or used-up count, or a failed
/// rewrite; `None` then tells the caller to stop.
fn apply_thread_view(pdu: &mut Pdu, view: Option<(usize, Option<Pdu>)>) -> Option<()> {
	let Some((hidden, latest)) = view else {
		drop_thread_bundle(pdu);
		return None;
	};

	if hidden == 0 && latest.is_none() {
		return Some(());
	}

	if let Some(latest) = latest {
		replace_thread_latest(pdu, latest.without_aggregations())?;
	}

	let count = pdu.thread_count().log_err();
	let count = thread_result_or_drop(pdu, count)?
		.map(|count| count.saturating_sub(hidden))
		.filter(|&count| count > 0);

	let Some(count) = count else {
		drop_thread_bundle(pdu);
		return None;
	};

	let counted = pdu.set_thread_count(count).log_err();

	thread_result_or_drop(pdu, counted)
}

/// The requester's own latest reply, reloaded with its private fields.
///
/// The stored latest event carries none of its sender's private fields (the
/// transaction ID, MSC4140's delay ID), nor does a reply the requester's view
/// swaps in. A requester who sent the latest reply is served it unfolded: those
/// fields kept (the transaction ID only on the device that sent the reply, when
/// that device was recorded), the aggregations stored on it dropped. `None` for anyone else
/// keeps the copy in place. An unreadable summary or a reply that fails to load
/// is an error, since its sender may not be served the copy without its delay
/// ID (MSC4140).
#[implement(Service)]
// Unspanned: span frames on this path overflow the debug-build worker stack.
async fn own_thread_latest(&self, requester: Requester<'_>, pdu: &Pdu) -> Result<Option<Pdu>> {
	let Some((event_id, _)) = pdu
		.thread_latest_event()
		.log_err()?
		.filter(|(_, sender)| sender.eq(requester.user_id))
	else {
		return Ok(None);
	};

	self.services
		.timeline
		.get_pdu(&event_id)
		.map_ok(|latest| latest.served_unfolded_to(Some(requester)))
		.map_ok(Some)
		.await
		.log_err()
}

/// Applies the requester's own latest reply to the served thread summary.
///
/// No reply of theirs serves the summary as is. An error or a failed rewrite
/// drops it, never serving the sender a copy without their private fields, and
/// `None` then tells the caller to stop.
fn apply_own_thread_latest(pdu: &mut Pdu, latest: Result<Option<Pdu>>) -> Option<()> {
	thread_result_or_drop(pdu, latest)?
		.map_or(Some(()), |latest| replace_thread_latest(pdu, latest))
}

/// Serves `latest` as the thread summary's latest event.
///
/// A failed rewrite drops the summary, never serving the copy it replaced, and
/// `None` then tells the caller to stop.
fn replace_thread_latest(pdu: &mut Pdu, latest: Pdu) -> Option<()> {
	let replaced = pdu
		.set_thread_latest_event(&latest.into_format())
		.log_err();

	thread_result_or_drop(pdu, replaced)
}

/// Whether one requester may be shown `pdu` inside an aggregation.
///
/// An event whose sender the requester ignores never is, not even a state
/// event, which other paths still serve (MSC2675); otherwise the room's history
/// visibility decides. The ignore test runs first because it reads nothing.
#[implement(Service)]
// Unspanned: span frames on this path overflow the debug-build worker stack.
pub(super) async fn shown_to(
	&self,
	sender_user: &UserId,
	ignored: Option<&IgnoredUserListEventContent>,
	pdu: &Pdu,
) -> bool {
	!is_ignored(ignored, pdu.sender())
		&& self
			.services
			.state_accessor
			.user_can_see_event(sender_user, pdu)
			.await
}

/// Whether the ignore list names any participant of a thread.
///
/// Unreadable participants count as ignored, so the summary is rebuilt rather
/// than served unfiltered.
#[implement(Service)]
#[tracing::instrument(skip_all, level = "trace")]
async fn ignores_participant(
	&self,
	ignored: Option<&IgnoredUserListEventContent>,
	root_id: &RawPduId,
) -> bool {
	self.services
		.threads
		.get_participants(root_id)
		.await
		.ok()
		.is_none_or(|participants| {
			participants
				.iter()
				.any(|user| is_ignored(ignored, user))
		})
}

/// Walks a thread's newest replies within the summary search limit.
///
/// Returns how many the requester may not be shown, and the newest one they
/// may. A reply that fails to load is skipped. The walk is sequential because
/// callers already serve events concurrently.
#[implement(Service)]
// Unspanned: span frames on this path overflow the debug-build worker stack.
// size firewall
#[boxed(debug)]
async fn walk_replies<'a>(
	&'a self,
	sender_user: &'a UserId,
	ignored: Option<&'a IgnoredUserListEventContent>,
	root_id: RawPduId,
) -> (usize, Option<Pdu>) {
	let limit = self
		.services
		.server
		.config
		.rooms
		.relations
		.thread_summary_search_limit;

	self.services
		.threads
		.thread_replies(root_id, limit)
		.ignore_err()
		.fold((0, None), async |(hidden, newest): (usize, Option<Pdu>), (_, reply)| {
			let shown = self.shown_to(sender_user, ignored, &reply).await;

			match shown {
				| true => (hidden, newest.or(Some(reply))),
				| false => (hidden.saturating_add(1), newest),
			}
		})
		.await
}

/// MSC4025: the stored thread bundle carries a full `latest_event` of any
/// sender; an erased hit swaps in the pruned form for this recipient. The
/// event load and membership check run only on the erased hit.
#[implement(Service)]
#[tracing::instrument(skip_all, level = "trace")]
async fn erase_thread_latest(&self, sender_user: &UserId, pdu: &mut Pdu) {
	let identity = pdu.thread_latest_event().log_err();

	let Some((event_id, sender)) = thread_result_or_drop(pdu, identity).flatten() else {
		return;
	};

	if !self.services.users.is_erased(&sender).await {
		return;
	}

	let latest = self.services.timeline.get_pdu(&event_id).await;
	let Some(latest) = thread_result_or_drop(pdu, latest) else {
		return;
	};

	let Some(pruned) = self
		.services
		.state_accessor
		.erased_view(sender_user, &latest)
		.await
	else {
		return;
	};

	replace_thread_latest(pdu, pruned);
}

fn thread_result_or_drop<T, E>(pdu: &mut Pdu, result: Result<T, E>) -> Option<T> {
	result
		.inspect_err(|_| drop_thread_bundle(pdu))
		.ok()
}

fn drop_thread_bundle(pdu: &mut Pdu) { pdu.remove_thread_bundle().log_err().ok(); }

/// Folds the latest reply's own edit and references into the thread summary.
///
/// The thread module aggregates its `latest_event` like any event (MSC3856), so
/// thread previews track edits. A latest reply with neither is served as it
/// stands, and one from an erased sender stays in its pruned form.
#[implement(Service)]
#[tracing::instrument(skip_all, level = "trace")]
async fn bundle_thread_latest(&self, requester: Requester<'_>, pdu: &mut Pdu) {
	let identity = pdu.thread_latest_event().log_err();

	let Some((event_id, _)) = thread_result_or_drop(pdu, identity).flatten() else {
		return;
	};

	let latest_event = self
		.services
		.timeline
		.get_pdu(&event_id)
		.map_ok(|latest| latest.served_unfolded_to(Some(requester)))
		.await
		.log_err();

	let Some(mut latest_event) = thread_result_or_drop(pdu, latest_event) else {
		return;
	};

	if self
		.services
		.state_accessor
		.erased_for(requester.user_id, &latest_event)
		.await
	{
		return;
	}

	let children = self.children(requester, &latest_event).await;

	if apply_children(&mut latest_event, children) {
		replace_thread_latest(pdu, latest_event);
	}
}

/// The newest edit and the references to fold into an event, each when enabled.
///
/// The edit is readied for the requester like any event served to them.
#[implement(Service)]
// Unspanned: span frames on this path overflow the debug-build worker stack.
async fn children(&self, requester: Requester<'_>, pdu: &Pdu) -> Children {
	let relations = self.services.server.config.rooms.relations;
	let replacement = relations
		.bundle_edits
		.then_async(|| self.newest_replacement(requester, pdu))
		.await
		.flatten()
		.map(|replacement| replacement.served_unfolded_to(Some(requester)));

	let references = relations
		.bundle_references
		.then_async(|| self.references(requester, pdu))
		.await
		.unwrap_or_default();

	(replacement, references)
}

/// Folds an event's children into its `unsigned`.
///
/// Returns whether any was folded in. A bundle that cannot be written is logged
/// and left out, which leaves the other in place.
fn apply_children(pdu: &mut Pdu, (replacement, references): Children) -> bool {
	let edited = replacement.is_some_and(|replacement| {
		pdu.set_replacement_bundle(&replacement.into_format())
			.log_err()
			.is_ok()
	});

	let referenced = !references.is_empty()
		&& pdu
			.set_reference_bundle(&references)
			.log_err()
			.is_ok();

	edited || referenced
}

/// MSC3925: the newest edit of `original` a requester may see, as a full event.
///
/// Only a valid edit counts: it shares the original's room, sender and type,
/// neither has a `state_key`, the original is not an edit itself, and an
/// unencrypted edit has an `m.new_content` object. Newest is by `origin_server_ts`, then by
/// the lexicographically largest `event_id`. An edit the room's history
/// visibility hides from the requester is passed over for the one before it.
///
/// `None` when nothing counts within the search limit, or when the requester
/// ignores the sender or must not see the edit after the sender's erasure. The
/// scan is sequential because callers already serve events concurrently.
#[implement(Service)]
// Unspanned: span frames on this path overflow the debug-build worker stack.
// size firewall
#[boxed(debug)]
async fn newest_replacement<'a>(
	&'a self,
	requester: Requester<'a>,
	original: &'a Pdu,
) -> Option<Pdu> {
	if !is_editable(original) {
		return None;
	}

	let original_id: PduId = self
		.services
		.timeline
		.get_pdu_id(original.event_id())
		.map_ok(Into::into)
		.await
		.ok()?;

	let limit = self
		.services
		.server
		.config
		.rooms
		.relations
		.edit_search_limit;

	let (_, edit) = self
		.replacement_rows(original_id, limit)
		.map(Ok)
		.try_fold(None, async |newest: Option<(u64, Pdu)>, (ts, edit_id)| {
			if newest
				.as_ref()
				.is_some_and(|(newest_ts, _)| ts != *newest_ts)
			{
				return Err(newest);
			}

			let edit = self
				.shown_edit(requester.user_id, original, edit_id)
				.await
				.map(|edit| (ts, edit));

			Ok(largest_id(newest, edit))
		})
		.await
		.unwrap_or_else(identity)?;

	let hidden = self
		.services
		.state_accessor
		.erased_for(requester.user_id, &edit)
		.or(self
			.services
			.users
			.user_is_ignored(edit.sender(), requester.user_id))
		.await;

	hidden.is_false().then_some(edit)
}

/// Whether edits of an event are bundled at all.
///
/// A redacted event, a state event and an event that is itself an edit take
/// none.
pub(super) fn is_editable(original: &Pdu) -> bool {
	!original.is_redacted()
		&& original.state_key().is_none()
		&& declared(original)
			.is_none_or(|relation| relation.rel_type != RelationType::Replacement)
}

/// Stream the timestamp and position of an event's stored edits, newest
/// timestamp first, from the typed index.
///
/// Rows of one timestamp are neighbours in order of arrival, so a caller settles
/// their tie itself. The limit counts rows read, whatever becomes of them.
#[implement(Service)]
fn replacement_rows(
	&self,
	original_id: PduId,
	limit: usize,
) -> impl Stream<Item = (u64, PduId)> + Send + '_ {
	let prefix = prefix(original_id.shortroomid, original_id.count, Tag::Replace);
	let seek: Seek = prefix
		.iter()
		.copied()
		.chain([u8::MAX; size_of::<u64>() * 2])
		.collect();

	self.db
		.relatesto_typed
		.rev_raw_keys_from(seek.as_slice())
		.ignore_err()
		.ready_take_while(move |key| key.starts_with(&prefix))
		.take(limit)
		.ready_filter_map(|key| {
			key_child(key).map(|edit_id| {
				let ts = u64_from_u8(&key[PREFIX_LEN..CHILD_COUNT_OFFSET]);

				(ts, edit_id)
			})
		})
}

/// Loads one stored edit, `None` unless it is valid and the room's history
/// visibility shows it to the user.
///
/// One that fails to load is `None` too, so the search goes on to an earlier
/// edit. Validity comes first because it reads nothing more.
#[implement(Service)]
// Unspanned: span frames on this path overflow the debug-build worker stack.
async fn shown_edit(&self, user_id: &UserId, original: &Pdu, edit_id: PduId) -> Option<Pdu> {
	let edit = self
		.services
		.timeline
		.get_pdu_from_id(&edit_id.into())
		.await
		.ok()
		.filter(|edit| is_valid_edit(original, edit))?;

	self.services
		.state_accessor
		.user_can_see_event(user_id, &edit)
		.await
		.then_some(edit)
}

/// Whether `edit` may replace the content of an editable `original`.
///
/// The new content of an encrypted edit is in its ciphertext, where only
/// clients can check it.
pub(super) fn is_valid_edit(original: &Pdu, edit: &Pdu) -> bool {
	!edit.is_redacted()
		&& edit.state_key().is_none()
		&& edit.room_id() == original.room_id()
		&& edit.sender() == original.sender()
		&& edit.kind() == original.kind()
		&& (*edit.kind() == TimelineEventType::RoomEncrypted || has_new_content(edit))
}

fn has_new_content(edit: &Pdu) -> bool {
	object_from_str(edit.content().get())
		.and_then(|EditContent { new_content }| new_content)
		.is_some_and(|new_content| new_content.get().starts_with('{'))
}

fn largest_id(newest: Option<(u64, Pdu)>, edit: Option<(u64, Pdu)>) -> Option<(u64, Pdu)> {
	newest
		.into_iter()
		.chain(edit)
		.max_by(|(_, a), (_, b)| a.event_id().cmp(b.event_id()))
}

/// The spec'd redacted form of a thread root whose sender the requester ignores.
///
/// Content side only (MSC3856). `None` when the ignore list does not hide the
/// root, or on a redaction failure, since serving it unredacted then matches the
/// reference implementation.
#[implement(Service)]
#[tracing::instrument(skip_all, level = "trace")]
pub async fn redacted_root(
	&self,
	ignored: Option<&IgnoredUserListEventContent>,
	root: &Pdu,
) -> Option<Pdu> {
	is_ignored_event(ignored, root)
		.then_async(async || {
			self.services
				.state
				.get_room_version_rules(root.room_id())
				.await
				.log_err()
				.ok()
				.and_then(|rules| root.redacted(&rules.redaction).log_err().ok())
		})
		.await
		.flatten()
}

#[cfg(test)]
mod tests {
	use serde_json::{Value, from_str, from_value, json};

	use super::*;

	#[test]
	fn thread_latest_load_error_drops_bundle() {
		let mut pdu = member_event(&json!({
			"age": 4612,
			"m.relations": {
				"m.replace": { "event_id": "$edit:example.com" },
				"m.thread": { "count": 3 },
			},
		}));

		let latest: Option<()> = thread_result_or_drop(&mut pdu, Err("missing latest event"));

		assert!(latest.is_none(), "load failure returned a latest event");

		let unsigned = unsigned_of(&pdu);

		assert!(
			unsigned["m.relations"].get("m.thread").is_none(),
			"failed load retained the thread bundle",
		);

		assert_eq!(
			unsigned["m.relations"]["m.replace"],
			json!({ "event_id": "$edit:example.com" }),
			"failed load removed a sibling relation",
		);
		assert_eq!(unsigned["age"], 4612, "failed load removed outer unsigned data");
	}

	#[test]
	fn swapped_latest_carries_no_stored_aggregations() {
		let hidden = json!({ "event_id": "$hidden:example.com" });
		let mut root = member_event(&json!({
			"m.relations": { "m.thread": { "count": 2, "latest_event": hidden } },
		}));

		// A reply rooting a thread of its own, as an older release allowed.
		let latest = member_event(&json!({ "m.relations": { "m.thread": { "count": 1 } } }));

		assert!(apply_thread_view(&mut root, Some((1, Some(latest)))).is_some());

		let thread = &unsigned_of(&root)["m.relations"]["m.thread"];

		assert_eq!(thread["count"], 1);
		assert_eq!(thread["latest_event"]["event_id"], "$member:example.com");
		assert!(
			thread["latest_event"].get("unsigned").is_none(),
			"the swapped-in reply kept its stored aggregations",
		);
	}

	fn member_event(unsigned: &Value) -> Pdu {
		from_value(json!({
			"type": "m.room.member",
			"content": { "membership": "join" },
			"event_id": "$member:example.com",
			"room_id": "!room:example.com",
			"sender": "@alice:example.com",
			"state_key": "@alice:example.com",
			"prev_events": ["$prev:example.com"],
			"auth_events": ["$auth:example.com"],
			"origin_server_ts": 1_838_188_000,
			"depth": 12,
			"hashes": { "sha256": "thishashcoversallfieldsincasethisisredacted" },
			"unsigned": unsigned,
		}))
		.expect("test fixture should deserialize as a valid PDU")
	}

	fn unsigned_of(pdu: &Pdu) -> Value {
		let unsigned = pdu
			.unsigned
			.as_ref()
			.expect("unsigned data should remain");

		from_str(unsigned.json().get()).expect("unsigned data should be valid JSON")
	}
}
