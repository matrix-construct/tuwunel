//! User and room account data storage.
//!
//! The service stores raw account data events behind monotonic update counters and maintains a
//! secondary index by room, user, and event type. Its streams expose changes for incremental sync.

mod direct;
mod push_rules;
mod room_tags;
#[cfg(test)]
mod tests;

use std::{
	borrow::Cow,
	ops::ControlFlow::{self, Break, Continue},
	sync::Arc,
};

use futures::{Stream, StreamExt, TryFutureExt, pin_mut};
use ruma::{
	OwnedUserId, RoomId, UserId,
	events::{
		AnyGlobalAccountDataEvent, AnyRawAccountDataEvent, AnyRoomAccountDataEvent,
		GlobalAccountDataEventType, RoomAccountDataEventType,
	},
	push::{RuleKind, Ruleset},
	serde::Raw,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value as JsonValue, json, value::RawValue as RawJsonValue};
use tuwunel_core::{
	Err, Result, at, err, implement,
	utils::{
		MutexMap, MutexMapGuard, ReadyExt, TryFutureExtExt, TryReadyExt,
		json::is_empty_object,
		result::{LogErr, NotFound},
		stream::{BroadbandExt, TryIgnore},
	},
};
use tuwunel_database::{
	Deserialized, Handle, Ignore, Interfix, Json, Map, Txn, deserialize_from_slice,
	keyval::KeyBuf, serialize_key,
};

pub(crate) use self::push_rules::judged_rules;
pub use self::room_tags::check_tag_names;

/// Maximum number of push rules one account may hold.
///
/// The ruleset is a single account-data blob rewritten in full on every
/// mutation and matched against every event for every local recipient, so the
/// count bounds the write cost and the per-event matching work alike.
pub const MAX_RULES: usize = 10_000;

/// Longest rule ID stored, in bytes.
///
/// Room IDs reach 255 bytes and are routinely used as rule IDs, so the ceiling
/// sits above that rather than at it.
pub const MAX_RULE_ID_BYTES: usize = 300;

/// Largest match and action data stored for one rule, in bytes.
///
/// Rule IDs are excluded and bounded separately by [`MAX_RULE_ID_BYTES`].
pub const MAX_RULE_BYTES: usize = 1024;

/// Stores and queries global and room-scoped account data.
///
/// Updates commit the secondary pointer and new event blob in one transaction while retaining
/// monotonic counters for sync. Typed accessors deserialize the complete account data event
/// envelope.
pub struct Service {
	services: Arc<crate::services::OnceServices>,
	db: Data,
	/// Serializes each user's updates, merges and erases, from the first read
	/// to the commit.
	///
	/// A superseded revision is keyed by a count that only the pointer names, so
	/// replacing it needs that read; skipping orphans on read instead would cost
	/// every sync. A merge holds the lock from its read of the stored event and an
	/// erase across its scans, so no update lands between either and its commit.
	/// An entry lives only while a writer for the user holds or awaits the lock.
	/// No holder takes a lock of another kind while holding this one. Only a
	/// forced state's replay holds several users' locks, taking them one at a
	/// time in ascending user order.
	updating: MutexMap<OwnedUserId, ()>,
}

struct Data {
	roomuserdataid_accountdata: Arc<Map>,
	roomusertype_roomuserdataid: Arc<Map>,
}

/// A stored account data event with its content left unparsed.
///
/// Only whether the content is empty matters to a reader of this, so the
/// content is borrowed as raw JSON rather than built into a value.
#[derive(Deserialize)]
struct Envelope<'a> {
	#[serde(borrow)]
	content: &'a RawJsonValue,
}

/// One user's account data update lock.
///
/// Held from the first read of the user's data to the commit of every revision
/// staged under it.
pub type Updating = MutexMapGuard<OwnedUserId, ()>;

/// An account data event checked for storage, ready to stage as its user's
/// current revision.
///
/// It carries no count: the caller staging it supplies the count that keys it.
pub struct Revision<'a> {
	room_id: Option<&'a RoomId>,
	user_id: &'a UserId,
	event_type: RoomAccountDataEventType,
	data: Cow<'a, JsonValue>,
}

/// The outcome of merging a change into a user's stored event.
///
/// `Ok(None)` means the stored event stays current and nothing is staged; an
/// error is the merge's failure.
pub type MergedRevision<'a> = Result<Option<Revision<'a>>>;

/// The key of a user's pointer to their current revision of an event type.
///
/// The value stored under it is that revision's encoded [`Blob`] key, so a
/// revision staged twice with one count reuses the blob key it names.
type Pointer<'a> = (Option<&'a RoomId>, &'a UserId, &'a RoomAccountDataEventType);

/// The key of one revision's blob, ordered by the count that keys it.
///
/// Only the [`Pointer`] naming it marks the revision current.
type Blob<'a> = (Option<&'a RoomId>, &'a UserId, u64, &'a RoomAccountDataEventType);

/// One step of a lookup: the event found, or the event key its pointer moved to.
type LookupStep<'a> = ControlFlow<Handle<'a>, Handle<'a>>;

/// A revision's encoded [`Pointer`] and [`Blob`] keys.
struct RevisionKeys<'a> {
	pointer: &'a [u8],
	blob: &'a [u8],
}

impl crate::Service for Service {
	fn build(args: &crate::Args<'_>) -> Result<Arc<Self>> {
		Ok(Arc::new(Self {
			services: args.services.clone(),
			db: Data {
				roomuserdataid_accountdata: args.db["roomuserdataid_accountdata"].clone(),
				roomusertype_roomuserdataid: args.db["roomusertype_roomuserdataid"].clone(),
			},
			updating: MutexMap::new(),
		}))
	}

	fn name(&self) -> &str { crate::service::make_name(std::module_path!()) }
}

/// Whether a ruleset has room for the rule with the given kind and ID.
///
/// A rule replacing one already present adds nothing, so only an unseen ID is
/// held against [`MAX_RULES`]. The ID is bounded here rather than at each call
/// site because a room ID serves as the rule ID for room rules and carries no
/// length of its own once arbitrary-length identifiers are accepted.
#[must_use]
pub fn admits_rule(ruleset: &Ruleset, kind: RuleKind, rule_id: &str) -> bool {
	rule_id.len() <= MAX_RULE_ID_BYTES
		&& (ruleset.get(kind, rule_id).is_some()
			|| ruleset.iter().take(MAX_RULES).count() < MAX_RULES)
}

/// Stores an account data event and replaces its previous revision.
///
/// The input must contain complete `type` and `content` fields. A new global counter value keys the
/// event blob, secondary pointer, and removal of the superseded blob in one transaction. One user's
/// updates take turns, so each replaces the revision the previous one stored.
///
/// # Panics
///
/// Panics when dispatching the global sequence number fails.
#[implement(Service)]
pub async fn update(
	&self,
	room_id: Option<&RoomId>,
	user_id: &UserId,
	event_type: RoomAccountDataEventType,
	data: &JsonValue,
) -> Result {
	let revision = Revision::new(room_id, user_id, event_type, Cow::Borrowed(data))?;

	// Taken before the count, so an update holds no sequence number of its own while it waits.
	let updating = self.lock(user_id).await;

	self.write(&updating, revision).await;

	Ok(())
}

impl<'a> Revision<'a> {
	/// Checks that an event holds the fields every stored revision carries.
	///
	/// Only their presence is checked: the event type is taken as given, not
	/// compared with the event's own `type`.
	///
	/// # Errors
	///
	/// Returns an invalid-parameter error when `data` lacks its `type` or
	/// `content` field.
	pub fn new(
		room_id: Option<&'a RoomId>,
		user_id: &'a UserId,
		event_type: RoomAccountDataEventType,
		data: Cow<'a, JsonValue>,
	) -> Result<Self> {
		if data.get("type").is_none() || data.get("content").is_none() {
			return Err!(Request(InvalidParam("Account data doesn't have all required fields.")));
		}

		Ok(Self { room_id, user_id, event_type, data })
	}
}

/// Takes a user's update lock.
///
/// Revisions read and staged under the returned guard commit before any other
/// update for the user reads, so its holder keeps it until that commit.
#[implement(Service)]
pub async fn lock(&self, user_id: &UserId) -> Updating { self.updating.lock(user_id).await }

/// Commits a revision as the user's current one, keyed by a new count.
///
/// The caller holds the user's update lock. The superseded revision is read
/// before the count is taken, so the write holds no sequence number while it
/// reads.
///
/// # Panics
///
/// Panics when dispatching the global sequence number fails.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn write(
	&self,
	_updating: &Updating,
	ref revision @ Revision { ref data, .. }: Revision<'_>,
) {
	let txn = self.services.db.txn();
	let pointer = pointer_key(revision);
	let prev = self.current_blob(&txn, &pointer).await;
	let count = self.services.globals.next_count();
	let blob = blob_key(revision, *count);
	let keys = RevisionKeys { pointer: &pointer, blob: &blob };

	self.stage_replacing(txn, keys, data, prev)
		.execute();
}

/// Stages an event as its user's current revision in a write the caller
/// commits.
///
/// The caller holds the user's update lock until that write commits, so the
/// pointer read here through the write names the revision this one replaces.
/// `count` keys the new revision, and the caller keeps its sequence-number
/// guard alive until the write commits.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
pub async fn stage(
	&self,
	txn: Txn,
	_updating: &Updating,
	ref revision @ Revision { ref data, .. }: Revision<'_>,
	count: u64,
) -> Txn {
	let pointer = pointer_key(revision);
	let prev = self.current_blob(&txn, &pointer).await;
	let blob = blob_key(revision, count);
	let keys = RevisionKeys { pointer: &pointer, blob: &blob };

	self.stage_replacing(txn, keys, data, prev)
}

/// Reads, through a write, the blob key a revision's pointer names.
///
/// The read's future holds no borrow of the write, which is not `Sync`, so a
/// caller's future stays `Send`.
#[implement(Service)]
fn current_blob<'a>(
	&'a self,
	txn: &'a Txn,
	pointer: &'a [u8],
) -> impl Future<Output = Option<KeyBuf>> + Send + 'a {
	txn.get(&self.db.roomusertype_roomuserdataid, pointer)
		.map_ok(|prev| KeyBuf::from_slice(&prev))
		.ok()
}

#[implement(Service)]
fn stage_replacing(
	&self,
	mut txn: Txn,
	RevisionKeys { pointer, blob }: RevisionKeys<'_>,
	data: &JsonValue,
	prev: Option<KeyBuf>,
) -> Txn {
	// Deleted first, so a revision staged again under the same key survives.
	if let Some(prev) = prev {
		txn.del_raw(&self.db.roomuserdataid_accountdata, prev);
	}

	txn.raw_put(&self.db.roomuserdataid_accountdata, blob, Json(data));
	txn.insert_raw(&self.db.roomusertype_roomuserdataid, pointer, blob);
	txn
}

fn pointer_key(Revision { room_id, user_id, event_type, .. }: &Revision<'_>) -> KeyBuf {
	let pointer: Pointer<'_> = (*room_id, *user_id, event_type);

	serialize_key(pointer).expect("failed to serialize the pointer key")
}

fn blob_key(Revision { room_id, user_id, event_type, .. }: &Revision<'_>, count: u64) -> KeyBuf {
	let blob: Blob<'_> = (*room_id, *user_id, count, event_type);

	serialize_key(blob).expect("failed to serialize the blob key")
}

/// Rewrites an account data event from its stored revision under the user's update lock.
///
/// `merge` receives the stored event and returns the one to store, or `None` to keep the stored one
/// and write nothing. A missing event and an MSC3391 tombstone both arrive as `None`, while any
/// other read failure arrives as the error, so each caller decides whether an unreadable value
/// blocks its change rather than having it replaced by one built from nothing. An error `merge`
/// returns is returned without a write, and no other write for the user lands between the read and
/// the write.
///
/// # Panics
///
/// Panics when dispatching the global sequence number fails.
#[implement(Service)]
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		?room_id,
		%user_id,
		%event_type,
	),
)]
pub async fn modify<T, F>(
	&self,
	room_id: Option<&RoomId>,
	user_id: &UserId,
	event_type: RoomAccountDataEventType,
	merge: F,
) -> Result
where
	T: for<'de> Deserialize<'de> + Serialize,
	F: FnOnce(Result<Option<T>>) -> Result<Option<T>> + Send,
{
	let updating = self.lock(user_id).await;

	if let Some(revision) = self
		.merged(&updating, room_id, user_id, event_type, merge)
		.await?
	{
		self.write(&updating, revision).await;
	}

	Ok(())
}

/// Builds the revision a merge makes of a user's stored event.
///
/// The caller holds the user's update lock, so the stored event read here
/// stays current until the revision commits. `merge` is applied as by
/// [`Service::modify`]; `None` from it means nothing to store.
///
/// # Errors
///
/// Returns an error if `merge` fails, its event cannot be encoded, or the
/// encoded event lacks `type` or `content`.
#[implement(Service)]
pub async fn merged<'a, T, F>(
	&self,
	_updating: &Updating,
	room_id: Option<&'a RoomId>,
	user_id: &'a UserId,
	event_type: RoomAccountDataEventType,
	merge: F,
) -> MergedRevision<'a>
where
	T: for<'de> Deserialize<'de> + Serialize,
	F: FnOnce(Result<Option<T>>) -> Result<Option<T>> + Send,
{
	let stored = self
		.stored_event(room_id, user_id, &event_type.to_cow_str())
		.await;

	let Some(event) = merge(stored)? else {
		return Ok(None);
	};

	let data = serde_json::to_value(event)?;

	Revision::new(room_id, user_id, event_type, Cow::Owned(data)).map(Some)
}

/// Reads the stored revision of an event for a merge.
///
/// A missing event and an MSC3391 tombstone are both absent; any other read or decode failure is
/// returned.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn stored_event<T>(
	&self,
	room_id: Option<&RoomId>,
	user_id: &UserId,
	kind: &str,
) -> Result<Option<T>>
where
	T: for<'de> Deserialize<'de>,
{
	self.get_raw(room_id, user_id, kind)
		.await
		.present()?
		.filter(|event| !is_tombstone(event))
		.map(|event| event.deserialized())
		.transpose()
}

/// Whether a stored account data event is an MSC3391 tombstone.
///
/// A deletion stores the event with empty content, which delta sync delivers so
/// clients drop their copy and every other read treats as absent.
#[must_use]
pub fn is_tombstone(event: &[u8]) -> bool {
	serde_json::from_slice(event).is_ok_and(|Envelope { content }| is_empty_object(content))
}

/// Replaces an account data event with an MSC3391 tombstone.
///
/// Delta sync surfaces the empty content so clients can apply the deletion. Zero-token V3 and V5
/// sync responses and client account-data GET routes treat the tombstone as absent.
///
/// # Panics
///
/// Panics when dispatching the global sequence number fails.
#[implement(Service)]
pub async fn delete(
	&self,
	room_id: Option<&RoomId>,
	user_id: &UserId,
	event_type: RoomAccountDataEventType,
) -> Result {
	let tombstone = json!({
		"type": event_type.to_string(),
		"content": {},
	});

	self.update(room_id, user_id, event_type, &tombstone)
		.await
}

/// Searches the global account data for a specific kind.
///
/// Global data is stored under no room, so one kind can be held once globally
/// and once in every room without collision. The record is the whole
/// `{type, content}` event, so `T` names the event rather than its content.
#[implement(Service)]
pub async fn get_global<T>(&self, user_id: &UserId, kind: GlobalAccountDataEventType) -> Result<T>
where
	T: for<'de> Deserialize<'de>,
{
	self.get_raw(None, user_id, &kind.to_string())
		.await
		.deserialized()
}

/// Searches the room account data for a specific kind.
///
/// The room scopes the lookup, so one kind may hold different data in each of
/// them. The record is the whole `{type, content}` event, so `T` names the
/// event rather than its content.
#[implement(Service)]
pub async fn get_room<T>(
	&self,
	room_id: &RoomId,
	user_id: &UserId,
	kind: RoomAccountDataEventType,
) -> Result<T>
where
	T: for<'de> Deserialize<'de>,
{
	self.get_raw(Some(room_id), user_id, &kind.to_string())
		.await
		.deserialized()
}

/// Loads a stored account data event without deserializing it.
///
/// The optional room ID selects room-scoped or global account data. The lookup resolves the
/// current secondary index entry before borrowing the raw event from storage. An update landing
/// between those two reads deletes the event the first one named, so the lookup follows the entry
/// to the event that replaced it. An entry naming an event that storage lacks reads as missing.
#[implement(Service)]
pub async fn get_raw(
	&self,
	room_id: Option<&RoomId>,
	user_id: &UserId,
	kind: &str,
) -> Result<Handle<'_>> {
	let pointer = serialize_key((room_id, user_id, kind))?;
	let event_key = self
		.db
		.roomusertype_roomuserdataid
		.get(&pointer)
		.await?;

	self.follow(&pointer, event_key).await
}

/// Reads the event a pointer named, or the one it names by now.
///
/// An update moves the pointer and deletes the superseded event in one
/// transaction, so a missing event under a moved pointer was replaced, and each
/// further step takes another update.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn follow<'a>(&'a self, pointer: &[u8], mut event_key: Handle<'a>) -> Result<Handle<'a>> {
	loop {
		match self.event_or_moved(pointer, event_key).await? {
			| Break(event) => return Ok(event),
			| Continue(moved) => event_key = moved,
		}
	}
}

/// Reads the event under a key, or the key its pointer has moved to since.
///
/// A missing event whose pointer has not moved is returned as the error, since
/// no update accounts for it.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn event_or_moved<'a>(
	&'a self,
	pointer: &[u8],
	event_key: Handle<'a>,
) -> Result<LookupStep<'a>> {
	let event = self
		.db
		.roomuserdataid_accountdata
		.get(&event_key)
		.await;

	if !event.is_missing() {
		return event.map(Break);
	}

	let current = self
		.db
		.roomusertype_roomuserdataid
		.get(pointer)
		.await?;

	if *current == *event_key {
		return event.map(Break);
	}

	Ok(Continue(current))
}

/// Streams account data changes after a counter value.
///
/// The optional upper bound is inclusive. Cursor and decoding failures are logged and omitted from
/// this convenience stream.
#[implement(Service)]
pub fn changes_since<'a>(
	&'a self,
	room_id: Option<&'a RoomId>,
	user_id: &'a UserId,
	since: u64,
	to: Option<u64>,
) -> impl Stream<Item = AnyRawAccountDataEvent> + Send + 'a {
	self.changes_since_fallible(room_id, user_id, since, to)
		.map(LogErr::log_err)
		.ignore_err()
}

/// Returns bounded account-data changes without suppressing failures.
///
/// The lower bound is exclusive and the optional upper bound is inclusive.
/// Cursor, decode, and deserialization failures remain in the stream for an
/// atomic caller to handle.
#[implement(Service)]
pub fn changes_since_fallible<'a>(
	&'a self,
	room_id: Option<&'a RoomId>,
	user_id: &'a UserId,
	since: u64,
	to: Option<u64>,
) -> impl Stream<Item = Result<AnyRawAccountDataEvent>> + Send + 'a {
	type Key<'a> = (Option<&'a RoomId>, &'a UserId, u64, Ignore);

	// Skip the data that's exactly at since, because we sent that last time
	let first_possible = (room_id, user_id, since.saturating_add(1));

	self.db
		.roomuserdataid_accountdata
		.stream_from(&first_possible)
		.ready_try_take_while(move |((room_id_, user_id_, count, _), _): &(Key<'_>, _)| {
			Ok(room_id == *room_id_ && user_id == *user_id_ && to.is_none_or(|to| *count <= to))
		})
		.ready_and_then(move |(_, v)| {
			match room_id {
				| Some(_) => serde_json::from_slice::<Raw<AnyRoomAccountDataEvent>>(v)
					.map(AnyRawAccountDataEvent::Room),
				| None => serde_json::from_slice::<Raw<AnyGlobalAccountDataEvent>>(v)
					.map(AnyRawAccountDataEvent::Global),
			}
			.map_err(|e| err!(Database("Database contains invalid account data: {e}")))
		})
}

/// Streams a user's current account data on a room, one event of each type.
///
/// The pointers name what is current, so a revision an old write race left
/// behind never shows. One replaced during the read is left out, and the next
/// sync delivers its replacement. A deletion is given only after `since`, when
/// the client may still hold the value from before it. A failed scan is logged
/// and ends the stream.
#[implement(Service)]
pub fn current_in_room<'a>(
	&'a self,
	room_id: &'a RoomId,
	user_id: &'a UserId,
	since: u64,
) -> impl Stream<Item = Raw<AnyRoomAccountDataEvent>> + Send + 'a {
	self.db
		.roomusertype_roomuserdataid
		.stream_prefix(&(Some(room_id), user_id, Interfix))
		.map(LogErr::log_err)
		.ready_take_while(Result::is_ok) // a failed cursor repeats its error without end
		.ready_filter_map(|row| {
			let (_, key): (Ignore, &[u8]) = row.ok()?;
			let (_, _, count, _): (Ignore, Ignore, u64, Ignore) =
				deserialize_from_slice(key).log_err().ok()?;

			Some((count, KeyBuf::from_slice(key)))
		})
		.broad_filter_map(async |(count, key)| {
			let event = self.room_event(&key).await?;

			Some((count, event))
		})
		.ready_filter(move |(count, event)| {
			*count > since || !is_tombstone(event.json().get().as_bytes())
		})
		.map(at!(1))
}

/// Reads one revision of a room's account data.
///
/// A missing revision is skipped silently, and any other read error is logged.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn room_event(&self, key: &[u8]) -> Option<Raw<AnyRoomAccountDataEvent>> {
	let event = self
		.db
		.roomuserdataid_accountdata
		.get(key)
		.await
		.optional()
		.log_err()
		.ok()??;

	serde_json::from_slice(&event)
		.map_err(|e| err!(Database("Database contains invalid account data: {e}")))
		.log_err()
		.ok()
}

/// Erases a user's account data within one MSC4025 namespace.
///
/// An absent room selects global data, while a room selects only that room's data. Rows yielded
/// successfully from both prefix scans are deleted together; scan errors are skipped. The user's
/// update lock spans the scans and the commit, so an update lands wholly before or after the
/// erase.
#[implement(Service)]
pub async fn erase_user(&self, user_id: &UserId, room_id: Option<&RoomId>) {
	let _updating = self.updating.lock(user_id).await;

	self.erase_rows(user_id, room_id).await;
}

#[implement(Service)]
async fn erase_rows(&self, user_id: &UserId, room_id: Option<&RoomId>) {
	let prefix = (room_id, user_id, Interfix);
	let mut txn = self.services.db.txn();

	self.db
		.roomuserdataid_accountdata
		.keys_prefix_raw(&prefix)
		.ignore_err()
		.ready_for_each(|key| txn.del_raw(&self.db.roomuserdataid_accountdata, key))
		.await;

	self.db
		.roomusertype_roomuserdataid
		.keys_prefix_raw(&prefix)
		.ignore_err()
		.ready_for_each(|key| txn.del_raw(&self.db.roomusertype_roomuserdataid, key))
		.await;

	txn.execute();
}

/// Returns the latest account data counter at or below an optional bound.
///
/// The lookup is scoped to one user and either global data or a single room. An empty scope produces
/// a not-found request error.
#[implement(Service)]
pub async fn last_count<'a>(
	&'a self,
	room_id: Option<&'a RoomId>,
	user_id: &'a UserId,
	upper: Option<u64>,
) -> Result<u64> {
	type Key<'a> = (Option<&'a RoomId>, &'a UserId, u64, Ignore);

	let upper = upper.unwrap_or(u64::MAX);
	let key = (room_id, user_id, upper, Interfix);
	let keys = self
		.db
		.roomuserdataid_accountdata
		.rev_keys_from(&key)
		.ignore_err()
		.ready_take_while(move |(room_id_, user_id_, ..): &Key<'_>| {
			room_id == *room_id_ && user_id == *user_id_
		})
		.map(at!(2));

	pin_mut!(keys);
	keys.next()
		.await
		.ok_or_else(|| err!(Request(NotFound("No account data found."))))
}
