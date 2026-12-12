use std::{
	borrow::Cow,
	collections::{BTreeMap, btree_map::Entry},
	fmt::{Formatter, Result as FmtResult},
	iter::from_fn,
};

use ruma::{
	CanonicalJsonObject, DeviceId, MilliSecondsSinceUnixEpoch, OwnedEventId, OwnedUserId, UserId,
	events::{AnySyncMessageLikeEvent, room::member::MembershipState},
	serde::Raw,
};
use serde::{
	Deserialize, Deserializer, Serialize, Serializer,
	de::{DeserializeSeed, Error as DeError, IgnoredAny, MapAccess, Visitor},
	ser::SerializeMap,
};
use serde_json::value::{RawValue as RawJsonValue, Value as JsonValue, to_raw_value};
use tuwunel_core::{Error, Result, err, implement, result::LogErr, utils::BoolExt, warn};

use super::{Pdu, Unsigned, with_unsigned};

/// The unstable MSC4140 key naming the delayed event an event was sent from.
///
/// It is stored in the sent event's unsigned data, and only the event's sender
/// is served it.
pub const DELAY_ID: &str = "org.matrix.msc4140.delay_id";

/// The unsigned key recording which device sent an event, beside its
/// transaction ID.
///
/// Its value is the device ID, or `null` for a send made without a device; an
/// event stored before the key was recorded has none. It decides which of the
/// sender's devices is served the transaction ID, and is served to nobody.
pub const SENDER_DEVICE: &str = "org.tuwunel.device_id";

/// Unsigned keys private to the event's sender, which a redaction keeps.
///
/// Every serving path strips these for anyone but the sender. The sender is never
/// served the device marker, and is served the transaction ID only on the
/// device the marker names, or on any device for an event stored before the
/// marker was recorded. Federation sends no unsigned data at all, and push rules
/// see none of these keys. The delay ID is listed under its unstable MSC4140
/// name and under the stable name Matrix 1.20 gives it.
pub const PRIVATE: [&str; 4] = ["transaction_id", DELAY_ID, "delay_id", SENDER_DEVICE];

/// The user an event is served to, and the device asking for it.
///
/// Serving paths hand it to the filter of the fields private to an event's
/// sender ([`Pdu::served_to`] and its siblings).
#[derive(Clone, Copy, Debug)]
pub struct Requester<'a> {
	/// The user the event is served to.
	pub user_id: &'a UserId,

	/// The device asking for the event, absent for a device-less request.
	pub device_id: Option<&'a DeviceId>,
}

type BorrowedObject<'a> = BTreeMap<Cow<'a, str>, &'a RawJsonValue>;
type JsonEntry<'a> = (JsonString<'a>, &'a RawJsonValue);

struct RelationBundle<'a> {
	unsigned: BorrowedObject<'a>,
	relations: BorrowedObject<'a>,
}

struct ThreadBundleFields<'a> {
	unsigned: BorrowedObject<'a>,
	relations: BorrowedObject<'a>,
	thread: BorrowedObject<'a>,
	latest_event: BorrowedObject<'a>,
	latest_event_unsigned: BorrowedObject<'a>,
}

struct RawObjectPatch<'a, 'raw, T> {
	object: &'a BorrowedObject<'raw>,
	field: &'static str,
	value: T,
}

struct RawObjectRemove<'a, 'raw> {
	object: &'a BorrowedObject<'raw>,
	field: &'a str,
}

struct BorrowedField<'a>(&'a str);

struct UniqueObject;

struct JsonString<'a>(Cow<'a, str>);

struct JsonStringVisitor;

#[derive(Serialize)]
struct ReferenceBundle<'a> {
	chunk: ReferenceChunk<'a>,
}

struct ReferenceChunk<'a>(&'a [OwnedEventId]);

#[derive(Serialize)]
struct ReferenceEvent<'a> {
	event_id: &'a OwnedEventId,
}

#[derive(Deserialize)]
struct Identity {
	event_id: OwnedEventId,
	sender: OwnedUserId,
}

/// Returns the event and its JSON form carrying the unsigned data it was built
/// with.
///
/// The receive path drops an event's unsigned data. For an event this server
/// built, that data can hold fields served only to its sender, such as the
/// MSC4140 delay ID. The event takes `unsigned` whole, while the JSON's unsigned
/// object is extended with its entries, which replace any key both hold.
/// Without `unsigned` both come back as they were; it fails when `unsigned` is
/// not a canonical JSON object.
#[implement(Pdu)]
pub fn with_built_unsigned(
	self,
	pdu_json: CanonicalJsonObject,
	unsigned: Option<Unsigned>,
) -> Result<(Self, CanonicalJsonObject)> {
	let Some(unsigned) = unsigned else {
		return Ok((self, pdu_json));
	};

	let pdu_json = with_unsigned(pdu_json, unsigned.deserialize()?);
	let pdu = Self { unsigned: Some(unsigned), ..self };

	Ok((pdu, pdu_json))
}

/// Returns the event without its private fields unless served to its sender.
///
/// The by-value form of [`Pdu::remove_private_unless_sender`], for chains that
/// own the event.
#[implement(Pdu)]
#[must_use]
pub fn without_private_unless_sender(mut self, requester: Option<Requester<'_>>) -> Self {
	self.remove_private_unless_sender(requester);

	self
}

/// Readies the event for serving to one requester.
///
/// Removes the private fields unless the requester sent the event, and adds the
/// event's current age. A failed age is logged and costs one optional field.
#[implement(Pdu)]
#[inline]
#[must_use]
pub fn served_to(mut self, requester: Option<Requester<'_>>) -> Self {
	self.remove_private_unless_sender(requester);
	self.add_age().log_err().ok();

	self
}

/// Removes the private unsigned fields unless the event is served to its sender.
///
/// The transaction ID is the sending client's own idempotency value, which it
/// matches its echo against, so only the device that sent the event keeps it
/// (MSC3970), or every device of the sender for an event stored before the
/// sending device was recorded. The delay ID names the delayed event the sender
/// scheduled, so every device of the sender keeps it. Nobody else sees either,
/// nobody sees the device marker, and a `None` requester is somebody else.
#[implement(Pdu)]
pub fn remove_private_unless_sender(&mut self, requester: Option<Requester<'_>>) {
	match requester.filter(|requester| self.sender == *requester.user_id) {
		| None => self.remove_private(),
		| Some(requester) => self.remove_private_unless_sending_device(requester.device_id),
	}
}

/// Removes the fields private to the sender from unsigned event metadata.
///
/// Other unsigned properties are retained and the object is re-encoded. An
/// event without unsigned data, or without the keys, is left unchanged. Unsigned
/// data that holds a key but cannot be parsed is logged and dropped whole, so
/// the event is still served.
#[implement(Pdu)]
pub fn remove_private(&mut self) { self.remove_unsigned(&PRIVATE); }

#[implement(Pdu)]
fn remove_unsigned(&mut self, keys: &[&str]) {
	self.rewrite_unsigned(keys, |unsigned| retained(unsigned, keys));
}

/// Rewrites unsigned event metadata that may hold one of `keys`.
///
/// Unsigned data whose raw text holds none of them is left unchanged unparsed.
/// Data that holds one but cannot be parsed is logged and dropped whole, so the
/// event is still served.
#[implement(Pdu)]
fn rewrite_unsigned(
	&mut self,
	keys: &[&str],
	rewrite: impl FnOnce(BorrowedObject<'_>) -> Result<Unsigned>,
) {
	let Some(unsigned) = &self.unsigned else {
		return;
	};

	let raw = unsigned.json();

	if !keys.iter().any(|key| raw.get().contains(key)) {
		return;
	}

	self.unsigned = raw_object(raw, "unsigned")
		.and_then(rewrite)
		.inspect_err(|error| self.warn_unreadable(error))
		.ok();
}

fn retained(mut unsigned: BorrowedObject<'_>, keys: &[&str]) -> Result<Unsigned> {
	unsigned.retain(|key, _| !keys.contains(&key.as_ref()));

	raw_as(&unsigned)
}

/// Removes the device marker, and the transaction ID unless the requesting
/// device is the one the marker names.
///
/// A `null` marker names a send made without a device. An event stored before
/// the marker was recorded keeps its transaction ID for every device of its
/// sender; unreadable unsigned data is dropped as [`Pdu::remove_private`]
/// describes.
#[implement(Pdu)]
fn remove_private_unless_sending_device(&mut self, device_id: Option<&DeviceId>) {
	self.rewrite_unsigned(&[SENDER_DEVICE], |unsigned| {
		without_device_private(unsigned, device_id)
	});
}

fn without_device_private(
	unsigned: BorrowedObject<'_>,
	device_id: Option<&DeviceId>,
) -> Result<Unsigned> {
	let sent_from = unsigned
		.get(SENDER_DEVICE)
		.copied()
		.map(|marker| serde_json::from_str(marker.get()))
		.transpose()?
		.map(|marker: Option<JsonString<'_>>| marker.map(|JsonString(id)| id));

	let other_device = sent_from.is_some_and(|sent_from| {
		sent_from
			.as_deref()
			.ne(&device_id.map(DeviceId::as_str))
	});

	let keys: &[&str] = if other_device {
		&[SENDER_DEVICE, "transaction_id"]
	} else {
		&[SENDER_DEVICE]
	};

	retained(unsigned, keys)
}

/// Returns the event without the marker of the device that sent it.
///
/// An appservice is sent its own users' events in this form: it is the client
/// that sent them, whichever device it spoke as, so it keeps their other
/// private fields.
#[implement(Pdu)]
#[must_use]
pub fn without_sender_device(mut self) -> Self {
	self.remove_unsigned(&[SENDER_DEVICE]);

	self
}

/// Readies the event for a path that serves it without folding aggregations.
///
/// Removes the private fields unless the requester sent the event, and the
/// stored aggregations always, since such a path folds none for the requester.
/// Unlike [`Pdu::served_to`], it adds no age.
#[implement(Pdu)]
#[must_use]
pub fn served_unfolded_to(self, requester: Option<Requester<'_>>) -> Self {
	self.without_private_unless_sender(requester)
		.without_aggregations()
}

/// Returns the event without the aggregations stored in its unsigned data.
///
/// The by-value form of [`Pdu::remove_aggregations`], for chains that own the
/// event.
#[implement(Pdu)]
#[must_use]
pub fn without_aggregations(mut self) -> Self {
	self.remove_aggregations();

	self
}

/// Removes the aggregations stored in unsigned event metadata.
///
/// Paths that serve an event without folding its aggregations for the
/// requester call this, since a stored thread bundle copies another user's
/// newest reply. All of `m.relations` goes, and an emptied object with it;
/// other fields are kept. Unsigned data that may hold the key but cannot be
/// read is logged and dropped whole, so the event is still served.
#[implement(Pdu)]
pub fn remove_aggregations(&mut self) {
	let Some(unsigned) = &self.unsigned else {
		return;
	};

	let raw = unsigned.json().get();

	// An escaped key spelling needs a backslash, so it cannot pass this guard.
	if !raw.contains("m.relations") && !raw.contains('\\') {
		return;
	}

	self.unsigned = without_relations(unsigned)
		.inspect_err(|error| self.warn_unreadable(error))
		.ok()
		.flatten();
}

fn without_relations(unsigned: &Unsigned) -> Result<Option<Unsigned>> {
	let object = raw_object(unsigned.json(), "unsigned")?;

	match object.len() {
		| _ if !object.contains_key("m.relations") => Ok(Some(unsigned.clone())),
		| 1 => Ok(None),
		| _ => raw_as(&RawObjectRemove::new(&object, "m.relations")).map(Some),
	}
}

/// Logs unsigned data dropped because it cannot be read.
///
/// Only a corrupt row, or one an earlier build stored (a remote event, or this
/// server's own join or knock built from a resident's template), has this
/// shape; repair it with `query raw put`. Stock release builds strip
/// `debug_warn!`, and nothing else would show it.
#[implement(Pdu)]
fn warn_unreadable(&self, error: &Error) {
	warn!(event_id = %self.event_id, %error, "Omitting unreadable unsigned data.");
}

/// State-section serving strips the stored `prev_content`/`prev_sender`
/// pair, dropping `unsigned` entirely when emptied; timeline serving keeps
/// the trio.
#[implement(Pdu)]
pub fn remove_prev_state(&mut self) -> Result {
	use BTreeMap as Map;

	let Some(unsigned) = &self.unsigned else {
		return Ok(());
	};

	let raw = unsigned.json().get();
	let prev_keys = raw.contains("\"prev_content\"") || raw.contains("\"prev_sender\"");
	if !prev_keys && raw != "{}" {
		return Ok(());
	}

	let mut unsigned: Map<&str, Raw<JsonValue>> = serde_json::from_str(raw)
		.map_err(|e| err!(Database("Invalid unsigned in pdu event: {e}")))?;

	unsigned.remove("prev_content");
	unsigned.remove("prev_sender");
	self.unsigned = unsigned
		.is_empty()
		.is_false()
		.then(|| to_raw_value(&unsigned))
		.transpose()?
		.map(Into::into);

	Ok(())
}

/// Adds the event's current age to unsigned metadata.
///
/// Age is the saturating millisecond difference between the current time and
/// `origin_server_ts`. Future timestamps can therefore produce a negative
/// value.
#[implement(Pdu)]
pub fn add_age(&mut self) -> Result {
	use BTreeMap as Map;

	let mut unsigned: Map<&str, Raw<JsonValue>> = self
		.unsigned
		.as_ref()
		.map(Unsigned::json)
		.map(RawJsonValue::get)
		.map_or_else(|| Ok(Map::new()), serde_json::from_str)
		.map_err(|e| err!(Database("Invalid unsigned in pdu event: {e}")))?;

	// deliberately allowing for the possibility of negative age
	let now: i128 = MilliSecondsSinceUnixEpoch::now().get().into();
	let then: i128 = self.origin_server_ts.into();
	let this_age = now.saturating_sub(then);

	unsigned.insert("age", raw_of(&this_age)?);
	self.unsigned = Some(to_raw_value(&unsigned)?.into());

	Ok(())
}

/// MSC4115: annotate the served event with the requesting user's room
/// membership at the time of the event.
#[implement(Pdu)]
pub fn add_membership(&mut self, membership: &MembershipState) -> Result {
	use BTreeMap as Map;

	let mut unsigned: Map<&str, Raw<JsonValue>> = self
		.unsigned
		.as_ref()
		.map(Unsigned::json)
		.map(RawJsonValue::get)
		.map_or_else(|| Ok(Map::new()), serde_json::from_str)
		.map_err(|e| err!(Database("Invalid unsigned in pdu event: {e}")))?;

	unsigned.insert("membership", raw_of(membership)?);
	self.unsigned = Some(to_raw_value(&unsigned)?.into());

	Ok(())
}

/// Adds or replaces a named bundled relation in unsigned metadata.
///
/// The related PDU is serialized under `unsigned.m.relations`; `None` stores an
/// empty object for the named relation. Existing unsigned properties are
/// retained.
#[implement(Pdu)]
pub fn add_relation(&mut self, name: &str, pdu: Option<&Pdu>) -> Result {
	use serde_json::Map;

	let mut unsigned: Map<String, JsonValue> = self
		.unsigned
		.as_ref()
		.map(Unsigned::json)
		.map(RawJsonValue::get)
		.map_or_else(|| Ok(Map::new()), serde_json::from_str)
		.map_err(|e| err!(Database("Invalid unsigned in pdu event: {e}")))?;

	let pdu = pdu
		.map(serde_json::to_value)
		.transpose()?
		.unwrap_or_else(|| JsonValue::Object(Map::new()));

	unsigned
		.entry("m.relations")
		.or_insert(JsonValue::Object(Map::new()))
		.as_object_mut()
		.map(|object| object.insert(name.to_owned(), pdu));

	self.unsigned = Some(to_raw_value(&unsigned)?.into());

	Ok(())
}

/// MSC3816: overwrite `unsigned.m.relations.m.thread.current_user_participated`
/// with a per-requester value. No-op when the event carries no thread bundle.
#[implement(Pdu)]
pub fn set_thread_participated(&mut self, participated: bool) -> Result {
	use serde_json::Map;

	let Some(unsigned) = self.unsigned.as_ref() else {
		return Ok(());
	};

	let mut unsigned: Map<String, JsonValue> = serde_json::from_str(unsigned.json().get())
		.map_err(|e| err!(Database("Invalid unsigned in pdu event: {e}")))?;

	let updated = unsigned
		.get_mut("m.relations")
		.and_then(JsonValue::as_object_mut)
		.and_then(|relations| relations.get_mut("m.thread"))
		.and_then(JsonValue::as_object_mut)
		.map(|thread| {
			thread.insert("current_user_participated".to_owned(), participated.into());
		})
		.is_some();

	if updated {
		self.unsigned = Some(to_raw_value(&unsigned)?.into());
	}

	Ok(())
}

/// Identifies the sender and event ID of a bundled thread preview.
///
/// MSC4025 uses the sender for the erasure check and the event ID to load the
/// event. The thread writer derives both fields from one validated event.
#[implement(Pdu)]
#[inline]
pub fn thread_latest_event(&self) -> Result<Option<(OwnedEventId, OwnedUserId)>> {
	self.unsigned
		.as_ref()
		.map(Unsigned::json)
		.map(thread_latest)
		.transpose()?
		.flatten()
		.map(thread_identity)
		.transpose()
}

/// Whether `unsigned.m.relations` contains an `m.thread` bundle.
///
/// This decodes object keys, so escaped spellings cannot bypass read-time
/// privacy handling.
#[implement(Pdu)]
pub fn has_thread_bundle(&self) -> Result<bool> {
	self.unsigned
		.as_ref()
		.map(Unsigned::json)
		.map(thread_bundle)
		.transpose()
		.map(|thread| thread.flatten().is_some())
}

/// MSC4025: overwrite `unsigned.m.relations.m.thread.latest_event`, serving
/// the pruned form of an erased sender's thread activity. No-op when the
/// event carries no thread bundle.
#[implement(Pdu)]
pub fn set_thread_latest_event(&mut self, latest: &Raw<AnySyncMessageLikeEvent>) -> Result {
	use serde_json::Map;

	let Some(unsigned) = self.unsigned.as_ref() else {
		return Ok(());
	};

	let latest = serde_json::to_value(latest)?;

	let mut unsigned: Map<String, JsonValue> = serde_json::from_str(unsigned.json().get())
		.map_err(|e| err!(Database("Invalid unsigned in pdu event: {e}")))?;

	let updated = unsigned
		.get_mut("m.relations")
		.and_then(JsonValue::as_object_mut)
		.and_then(|relations| relations.get_mut("m.thread"))
		.and_then(JsonValue::as_object_mut)
		.map(|thread| {
			thread.insert("latest_event".to_owned(), latest);
		})
		.is_some();

	if updated {
		self.unsigned = Some(to_raw_value(&unsigned)?.into());
	}

	Ok(())
}

/// Removes a thread preview transaction ID unless served to its own sender.
///
/// Stored thread bundles predate write-side sanitization, so this rewrites the
/// nested event at serve time while retaining its other unsigned properties.
/// A missing or invalid sender returns an error so callers can fail closed.
#[implement(Pdu)]
pub fn remove_thread_latest_transaction_id_unless_sender(&mut self, user_id: &UserId) -> Result {
	if let Some(unsigned) = self
		.unsigned
		.as_ref()
		.map(Unsigned::json)
		.map(|raw| thread_without_transaction_id(raw, user_id))
		.transpose()?
		.flatten()
	{
		self.unsigned = Some(unsigned);
	}

	Ok(())
}

fn thread_without_transaction_id(
	raw: &RawJsonValue,
	user_id: &UserId,
) -> Result<Option<Unsigned>> {
	thread_transaction_sender(raw)?
		.map(|sender| serde_json::from_str(sender.get()))
		.transpose()
		.map_err(|error| err!(Database("Invalid sender in thread latest event: {error}")))?
		.filter(|JsonString(sender)| sender != user_id.as_str())
		.map(|JsonString(sender)| {
			UserId::parse(sender.as_ref())
				.map_err(|error| err!(Database("Invalid sender in thread latest event: {error}")))
				.and_then(|_| ThreadBundleFields::parse(raw)?.without_transaction_id())
		})
		.transpose()
}

fn thread_transaction_sender(raw: &RawJsonValue) -> Result<Option<&RawJsonValue>> {
	thread_latest(raw)?
		.map(transaction_sender)
		.transpose()
		.map(Option::flatten)
}

fn transaction_sender(latest_event: &RawJsonValue) -> Result<Option<&RawJsonValue>> {
	let sender = || {
		raw_field(latest_event, "sender", "thread latest event")?.ok_or_else(|| {
			err!(Database("Thread latest event with transaction ID has no sender"))
		})
	};

	raw_field(latest_event, "unsigned", "thread latest event")?
		.map(|unsigned| raw_field(unsigned, "transaction_id", "thread latest event unsigned"))
		.transpose()?
		.flatten()
		.map(|_| sender())
		.transpose()
}

fn thread_latest(raw: &RawJsonValue) -> Result<Option<&RawJsonValue>> {
	thread_bundle(raw)?
		.map(|thread| raw_field(thread, "latest_event", "thread bundle"))
		.transpose()
		.map(Option::flatten)
}

fn thread_bundle(raw: &RawJsonValue) -> Result<Option<&RawJsonValue>> {
	raw_field(raw, "m.relations", "unsigned")?
		.map(|relations| raw_field(relations, "m.thread", "bundled relations"))
		.transpose()
		.map(Option::flatten)
}

fn thread_identity(raw: &RawJsonValue) -> Result<(OwnedEventId, OwnedUserId)> {
	serde_json::from_str(raw.get())
		.map(|Identity { event_id, sender }| (event_id, sender))
		.map_err(|error| err!(Database("Invalid thread latest event in PDU event: {error}")))
}

/// Excise `m.thread` from `unsigned.m.relations`, retaining unrelated data.
///
/// Empty relation and unsigned objects are removed with the bundle.
#[implement(Pdu)]
pub fn remove_thread_bundle(&mut self) -> Result {
	remove_relation_bundle(self, "m.thread")
		.or_else(|_| remove_relation_bundle_canonical(self, "m.thread"))
}

/// Canonicalize malformed or ambiguous relation objects while removing only
/// the requested relation. This allocation is reserved for the error path of
/// the borrowed surgical rewrite.
fn remove_relation_bundle_canonical(pdu: &mut Pdu, relation_type: &str) -> Result {
	let Some(raw) = pdu.unsigned.as_ref() else {
		return Ok(());
	};

	let mut unsigned: JsonValue = serde_json::from_str(raw.json().get())?;
	let unsigned = unsigned
		.as_object_mut()
		.ok_or_else(|| err!(Database("Invalid unsigned object in PDU event")))?;

	let remove_relations = match unsigned.get_mut("m.relations") {
		| None => return Ok(()),
		| Some(JsonValue::Object(relations)) => {
			relations.remove(relation_type);
			relations.is_empty()
		},
		| Some(_) => true,
	};

	if remove_relations {
		unsigned.remove("m.relations");
	}

	pdu.unsigned = if unsigned.is_empty() {
		None
	} else {
		Some(raw_as(unsigned)?)
	};

	Ok(())
}

fn remove_relation_bundle(pdu: &mut Pdu, relation_type: &str) -> Result {
	if let Some(unsigned) = pdu
		.unsigned
		.as_ref()
		.map(Unsigned::json)
		.map(|raw| RelationBundle::parse(raw, relation_type))
		.transpose()?
		.flatten()
		.map(|bundle| bundle.without(relation_type))
		.transpose()?
	{
		pdu.unsigned = unsigned;
	}

	Ok(())
}

#[implement(RelationBundle, generics = "<'a>", params = "<'a>")]
fn parse(raw: &'a RawJsonValue, relation_type: &str) -> Result<Option<Self>> {
	let unsigned = raw_object(raw, "unsigned")?;

	unsigned
		.get("m.relations")
		.copied()
		.map(|relations| raw_object(relations, "bundled relations"))
		.transpose()
		.map(|relations| {
			relations
				.filter(|relations| relations.contains_key(relation_type))
				.map(|relations| Self { unsigned, relations })
		})
}

#[implement(RelationBundle, generics = "<'a>", params = "<'a>")]
fn without(&self, relation_type: &str) -> Result<Option<Unsigned>> {
	match self.relations.len() {
		| 1 => self
			.unsigned
			.len()
			.ne(&1)
			.then(|| raw_as(&RawObjectRemove::new(&self.unsigned, "m.relations")))
			.transpose(),
		| _ => {
			let relations = RawObjectRemove::new(&self.relations, relation_type);
			let unsigned = RawObjectPatch::new(&self.unsigned, "m.relations", relations);

			raw_as(&unsigned).map(Some)
		},
	}
}

/// The stored reply count of `unsigned.m.relations.m.thread`.
///
/// It counts every reply, so a requester's view subtracts the replies it hides.
/// `None` when the event carries no thread bundle or the bundle no count.
#[implement(Pdu)]
pub fn thread_count(&self) -> Result<Option<usize>> {
	self.unsigned
		.as_ref()
		.map(Unsigned::json)
		.map(thread_bundle)
		.transpose()?
		.flatten()
		.map(|thread| raw_field(thread, "count", "thread bundle"))
		.transpose()?
		.flatten()
		.map(|count| serde_json::from_str(count.get()))
		.transpose()
		.map_err(|error| err!(Database("Invalid thread count in PDU event: {error}")))
}

/// MSC3856: overwrite `unsigned.m.relations.m.thread.count` for one requester.
///
/// The value leaves out the replies that requester may not see. No-op when the
/// event carries no thread bundle.
#[implement(Pdu)]
pub fn set_thread_count(&mut self, count: usize) -> Result {
	use serde_json::Map;

	let Some(unsigned) = self.unsigned.as_ref() else {
		return Ok(());
	};

	let mut unsigned: Map<String, JsonValue> = serde_json::from_str(unsigned.json().get())
		.map_err(|e| err!(Database("Invalid unsigned in pdu event: {e}")))?;

	let updated = unsigned
		.get_mut("m.relations")
		.and_then(JsonValue::as_object_mut)
		.and_then(|relations| relations.get_mut("m.thread"))
		.and_then(JsonValue::as_object_mut)
		.map(|thread| {
			thread.insert("count".to_owned(), count.into());
		})
		.is_some();

	if updated {
		self.unsigned = Some(to_raw_value(&unsigned)?.into());
	}

	Ok(())
}

/// MSC3925: fold the newest `m.replace` edit into
/// `unsigned.m.relations.m.replace` as the full replacement event, preserving
/// an existing bundle such as `m.thread` and creating `unsigned` when absent.
#[implement(Pdu)]
pub fn set_replacement_bundle(&mut self, replacement: &Raw<AnySyncMessageLikeEvent>) -> Result {
	use BTreeMap as Map;

	type Object = Map<String, Raw<JsonValue>>;

	let parse = |raw: &RawJsonValue| -> Result<Object> {
		serde_json::from_str(raw.get())
			.map_err(|e| err!(Database("Invalid object in pdu unsigned: {e}")))
	};

	let mut unsigned: Object = self
		.unsigned
		.as_ref()
		.map(|unsigned| parse(unsigned.json()))
		.transpose()?
		.unwrap_or_default();

	let mut relations: Object = unsigned
		.get("m.relations")
		.map(|relations| parse(relations.json()))
		.transpose()?
		.unwrap_or_default();

	relations.insert("m.replace".to_owned(), replacement.cast_ref().clone());
	unsigned.insert("m.relations".to_owned(), to_raw_value(&relations)?.into());
	self.unsigned = Some(to_raw_value(&unsigned)?.into());

	Ok(())
}

/// Inverse of `set_replacement_bundle`: excise `m.replace` from
/// `unsigned.m.relations`, dropping `m.relations` when the excision empties
/// it and `unsigned` when that leaves nothing.
#[implement(Pdu)]
pub fn remove_replacement_bundle(&mut self) -> Result {
	remove_relation_bundle(self, "m.replace")
}

/// MSC2675/MSC3267: fold reference relations into
/// `unsigned.m.relations.m.reference` as `{ chunk: [{ event_id }, ...] }`,
/// preserving an existing bundle such as `m.thread` or `m.replace` and creating
/// `unsigned` when absent.
#[implement(Pdu)]
pub fn set_reference_bundle(&mut self, event_ids: &[OwnedEventId]) -> Result {
	let unsigned = self
		.unsigned
		.as_ref()
		.map(|unsigned| raw_object(unsigned.json(), "unsigned"))
		.transpose()?
		.unwrap_or_default();

	let relations = unsigned
		.get("m.relations")
		.copied()
		.map(|relations| raw_object(relations, "bundled relations"))
		.transpose()?
		.unwrap_or_default();

	let reference = ReferenceBundle { chunk: ReferenceChunk(event_ids) };
	let relations = RawObjectPatch::new(&relations, "m.reference", reference);
	let unsigned = RawObjectPatch::new(&unsigned, "m.relations", relations);
	self.unsigned = Some(raw_as(&unsigned)?);

	Ok(())
}

impl<'de> Deserialize<'de> for JsonString<'de> {
	fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
	where
		D: Deserializer<'de>,
	{
		deserializer.deserialize_str(JsonStringVisitor)
	}
}

impl<'de> Visitor<'de> for JsonStringVisitor {
	type Value = JsonString<'de>;

	fn expecting(&self, formatter: &mut Formatter<'_>) -> FmtResult {
		formatter.write_str("a JSON string")
	}

	fn visit_borrowed_str<E>(self, value: &'de str) -> Result<Self::Value, E> {
		Ok(JsonString(Cow::Borrowed(value)))
	}

	fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
	where
		E: DeError,
	{
		Ok(JsonString(Cow::Owned(value.to_owned())))
	}

	fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
		Ok(JsonString(Cow::Owned(value)))
	}
}

impl<'de> DeserializeSeed<'de> for BorrowedField<'_> {
	type Value = Option<&'de RawJsonValue>;

	fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
	where
		D: Deserializer<'de>,
	{
		deserializer.deserialize_map(self)
	}
}

impl<'de> Visitor<'de> for BorrowedField<'_> {
	type Value = Option<&'de RawJsonValue>;

	fn expecting(&self, formatter: &mut Formatter<'_>) -> FmtResult {
		write!(formatter, "an object containing {}", self.0)
	}

	fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
	where
		A: MapAccess<'de>,
	{
		let mut value = None; // MapAccess key/value reads share the cursor.

		while let Some(JsonString(field)) = map.next_key()? {
			value = match field.as_ref() {
				| field if field != self.0 => map.next_value().map(|_: IgnoredAny| value),
				| _ if value.is_some() =>
					Err(A::Error::custom(format_args!("duplicate field `{field}`"))),
				| _ => map.next_value().map(Some),
			}?;
		}

		Ok(value)
	}
}

impl<'de> DeserializeSeed<'de> for UniqueObject {
	type Value = BorrowedObject<'de>;

	fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
	where
		D: Deserializer<'de>,
	{
		deserializer.deserialize_map(self)
	}
}

impl<'de> Visitor<'de> for UniqueObject {
	type Value = BorrowedObject<'de>;

	fn expecting(&self, formatter: &mut Formatter<'_>) -> FmtResult {
		formatter.write_str("an object without duplicate fields")
	}

	fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
	where
		A: MapAccess<'de>,
	{
		from_fn(|| map.next_entry().transpose()).try_fold(
			BorrowedObject::new(),
			|mut object, entry: Result<JsonEntry<'de>, A::Error>| {
				let (JsonString(field), value) = entry?;

				match object.entry(field) {
					| Entry::Occupied(entry) =>
						Err(A::Error::custom(format_args!("duplicate field `{}`", entry.key()))),
					| Entry::Vacant(entry) => {
						entry.insert(value);

						Ok(object)
					},
				}
			},
		)
	}
}

#[implement(ThreadBundleFields, generics = "<'a>", params = "<'a>")]
fn parse(raw: &'a RawJsonValue) -> Result<Self> {
	let child = |object: &BorrowedObject<'a>, field, name| {
		object
			.get(field)
			.ok_or_else(|| {
				err!(Database("Thread transaction probe disagreed with bundle parser"))
			})
			.and_then(|raw| raw_object(raw, name))
	};

	let unsigned = raw_object(raw, "unsigned")?;
	let relations = child(&unsigned, "m.relations", "bundled relations")?;
	let thread = child(&relations, "m.thread", "thread bundle")?;
	let latest_event = child(&thread, "latest_event", "thread latest event")?;
	let latest_event_unsigned = child(&latest_event, "unsigned", "thread latest event unsigned")?;

	Ok(Self {
		unsigned,
		relations,
		thread,
		latest_event,
		latest_event_unsigned,
	})
}

#[implement(ThreadBundleFields, generics = "<'a>", params = "<'a>")]
fn without_transaction_id<U, const N: usize>(&self) -> Result<Raw<U, N>> {
	let latest_event_unsigned =
		RawObjectRemove::new(&self.latest_event_unsigned, "transaction_id");

	let latest_event = RawObjectPatch::new(&self.latest_event, "unsigned", latest_event_unsigned);
	let thread = RawObjectPatch::new(&self.thread, "latest_event", latest_event);
	let relations = RawObjectPatch::new(&self.relations, "m.thread", thread);
	let unsigned = RawObjectPatch::new(&self.unsigned, "m.relations", relations);

	raw_as(&unsigned)
}

impl<'a, 'raw, T> RawObjectPatch<'a, 'raw, T> {
	fn new(object: &'a BorrowedObject<'raw>, field: &'static str, value: T) -> Self {
		Self { object, field, value }
	}
}

impl<T: Serialize> Serialize for RawObjectPatch<'_, '_, T> {
	fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
	where
		S: Serializer,
	{
		let present = self.object.contains_key(self.field);
		let len = self
			.object
			.len()
			.saturating_add(usize::from(!present));

		let map = self.object.iter().try_fold(
			serializer.serialize_map(Some(len))?,
			|mut map, (field, value)| {
				match field.as_ref() == self.field {
					| true => map.serialize_entry(field, &self.value),
					| false => map.serialize_entry(field, value),
				}?;

				Ok(map)
			},
		)?;

		present
			.is_false()
			.then_some(self.field)
			.into_iter()
			.try_fold(map, |mut map, field| {
				map.serialize_entry(field, &self.value)?;

				Ok(map)
			})
			.and_then(SerializeMap::end)
	}
}

impl<'a, 'raw> RawObjectRemove<'a, 'raw> {
	fn new(object: &'a BorrowedObject<'raw>, field: &'a str) -> Self { Self { object, field } }
}

impl Serialize for RawObjectRemove<'_, '_> {
	fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
	where
		S: Serializer,
	{
		self.object
			.iter()
			.filter(|(field, _)| field.as_ref() != self.field)
			.try_fold(
				serializer.serialize_map(Some(self.object.len().saturating_sub(1)))?,
				|mut map, (field, value)| {
					map.serialize_entry(field, value)?;

					Ok(map)
				},
			)
			.and_then(SerializeMap::end)
	}
}

impl Serialize for ReferenceChunk<'_> {
	fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
	where
		S: Serializer,
	{
		serializer.collect_seq(
			self.0
				.iter()
				.map(|event_id| ReferenceEvent { event_id }),
		)
	}
}

fn raw_object<'a>(raw: &'a RawJsonValue, name: &str) -> Result<BorrowedObject<'a>> {
	deserialize_raw(raw, UniqueObject, name)
}

fn raw_field<'a>(
	raw: &'a RawJsonValue,
	field: &str,
	name: &str,
) -> Result<Option<&'a RawJsonValue>> {
	deserialize_raw(raw, BorrowedField(field), name)
}

fn deserialize_raw<'a, D>(raw: &'a RawJsonValue, seed: D, name: &str) -> Result<D::Value>
where
	D: DeserializeSeed<'a>,
{
	let mut deserializer = serde_json::Deserializer::from_str(raw.get());

	seed.deserialize(&mut deserializer)
		.and_then(|value| deserializer.end().map(|()| value))
		.map_err(|error| err!(Database("Invalid {name} object in PDU event: {error}")))
}

/// Serializes `value` into raw JSON labeled as `U`.
///
/// `Raw<T, N>` has identical layout for every phantom `T` at fixed `N`.
/// Callers must ensure that the serialized JSON is valid for `U`.
#[inline]
fn raw_as<T, U, const N: usize>(value: &T) -> Result<Raw<U, N>>
where
	T: Serialize,
{
	Raw::<T, N>::new(value)
		.map(|raw| raw.cast_ref_unchecked::<U>().clone())
		.map_err(Into::into)
}

#[inline]
fn raw_of<T: Serialize>(value: &T) -> Result<Raw<JsonValue>> { raw_as(value) }
