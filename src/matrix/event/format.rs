use std::{fmt::Display, mem::take};

use ruma::{
	CanonicalJsonMemberOptional as JsonMember, CanonicalJsonMembersOptional as JsonMembers,
	CanonicalJsonObject, CanonicalJsonValue, Int, RoomId,
	events::{
		AnyMessageLikeEvent, AnyStateEvent, AnyStrippedStateEvent, AnySyncMessageLikeEvent,
		AnySyncStateEvent, AnySyncTimelineEvent, AnyTimelineEvent, StateEvent,
		room::member::RoomMemberEventContent, space::child::HierarchySpaceChildEvent,
	},
	serde::Raw,
};
use serde_json::{
	from_str,
	value::{RawValue as RawJsonValue, to_raw_value},
};
use tuwunel_core::{debug_warn, utils::time::now_millis};

use super::{
	Event,
	redact::{copy, copy_stored},
	sticky::{
		STICKY_KEY, STICKY_TTL_KEY, STICKY_TTL_UNSTABLE_KEY, STICKY_UNSTABLE_KEY,
		nested_duration, nested_remaining,
	},
};
use crate::pdu::{PRIVATE_UNSIGNED, nests_as_unsigned};

/// Owns an event for conversion into a Ruma event envelope.
///
/// `From` implementations select the fields required by each client event
/// shape. Consuming the wrapper also consumes the source event. The optional
/// instant judges MSC4354 stickiness; without one a sticky event reads the
/// clock.
pub struct Owned<E: Event>(pub(super) E, pub(super) Option<u64>);

/// Borrows an event for conversion into a Ruma event envelope.
///
/// `From` implementations select the fields required by each client event
/// shape. The source event remains available after conversion. The optional
/// instant judges MSC4354 stickiness; without one a sticky event reads the
/// clock.
pub struct Ref<'a, E: Event>(pub(super) &'a E, pub(super) Option<u64>);

/// Paths in `unsigned` to the bundled events a room format names the room on.
///
/// A bundled event is served in the form of the event that bundles it
/// (MSC3440), and only the room formats carry a `room_id`. The bundled copies
/// are made in the sync form, which has none: an edit (MSC3925), the thread's
/// latest reply, and that reply's own edit.
const ROOM_BUNDLES: &[&[&str]] =
	&[&["m.relations", "m.replace"], &["m.relations", "m.thread", "latest_event"], &[
		"m.relations",
		"m.thread",
		"latest_event",
		"unsigned",
		"m.relations",
		"m.replace",
	]];

/// Paths in `unsigned` to the event copies served with their own remaining
/// sticky time (MSC4354).
///
/// Both are stored without `unsigned`, so the time is added as they are
/// served.
const NESTED_EVENTS: &[&[&str]] =
	&[&["m.relations", "m.thread", "latest_event"], &["redacted_because"]];

pub(super) fn to_sync_message_like_without_unsigned<E: Event>(
	event: &E,
) -> Raw<AnySyncMessageLikeEvent> {
	let (redacts, content) = copy(event);
	let event_type = event.event_type().to_cow_str();
	let members: [JsonMember<_>; _] = [
		("content", parsed(event, "content", content.json())),
		("event_id", Some(event.event_id().as_str().into())),
		(STICKY_UNSTABLE_KEY, sticky_object(event)),
		("origin_server_ts", Some(event.origin_server_ts().get().into())),
		("redacts", redacts.map(|e| e.as_str().into())),
		("sender", Some(event.sender().as_str().into())),
		("state_key", event.state_key().map(Into::into)),
		(STICKY_KEY, sticky_object(event)),
		("type", Some(event_type.as_ref().into())),
		("unsigned", None),
	];

	to_raw_value(&JsonMembers(&members))
		.map(Raw::from_json)
		.expect("Failed to serialize Event value")
}

fn sticky_object<E: Event>(event: &E) -> Option<CanonicalJsonValue> {
	event
		.sticky()
		.and_then(|sticky| duration_object(sticky.duration_ms))
}

fn duration_object(duration_ms: u64) -> Option<CanonicalJsonValue> {
	Int::try_from(duration_ms)
		.map(CanonicalJsonValue::Integer)
		.map(|duration| CanonicalJsonValue::Object([("duration_ms".into(), duration)].into()))
		.ok()
}

impl<E: Event> From<Owned<E>> for Raw<AnySyncTimelineEvent> {
	fn from(Owned(event, now): Owned<E>) -> Self { Ref(&event, now).into() }
}

impl<'a, E: Event> From<Ref<'a, E>> for Raw<AnySyncTimelineEvent> {
	fn from(Ref(event, now): Ref<'a, E>) -> Self {
		sync_timeline(event, sync_unsigned(event, now))
	}
}

/// Serializes the sync timeline form push rule conditions evaluate.
///
/// The unsigned fields private to the event's sender are left out whoever owns
/// the rule, so no condition can match them; the rest of `unsigned` stays. The
/// evaluator parses the event whole and panics on one it cannot parse, so
/// `unsigned` is left out when it nests too deeply for that.
pub(super) fn to_push_format<E: Event>(event: &E) -> Raw<AnySyncTimelineEvent> {
	let unsigned = sync_unsigned(event, None)
		.map(without_private)
		.filter(|unsigned| evaluable(event, unsigned));

	sync_timeline(event, unsigned)
}

fn evaluable<E: Event>(event: &E, unsigned: &CanonicalJsonValue) -> bool {
	let parses = nests_as_unsigned(unsigned);

	if !parses {
		warn_omitted(event, "unsigned", "nested too deeply for push rules");
	}

	parses
}

fn sync_timeline<E: Event>(
	event: &E,
	unsigned: Option<CanonicalJsonValue>,
) -> Raw<AnySyncTimelineEvent> {
	let (redacts, content) = copy(event);
	let content = parsed(event, "content", content.json());
	let event_id = event.event_id().as_str().into();
	let origin_server_ts = event.origin_server_ts().get().into();
	let sender = event.sender().as_str().into();
	let event_type = event.event_type().to_string().into();
	let members: [JsonMember<_>; _] = [
		("content", content),
		("event_id", Some(event_id)),
		(STICKY_UNSTABLE_KEY, sticky_object(event)),
		("origin_server_ts", Some(origin_server_ts)),
		("redacts", redacts.map(|e| e.as_str().into())),
		("sender", Some(sender)),
		("state_key", event.state_key().map(Into::into)),
		(STICKY_KEY, sticky_object(event)),
		("type", Some(event_type)),
		("unsigned", unsigned),
	];

	to_raw_value(&JsonMembers(&members))
		.map(Raw::from_json)
		.expect("Failed to serialize Event value")
}

fn without_private(mut unsigned: CanonicalJsonValue) -> CanonicalJsonValue {
	if let CanonicalJsonValue::Object(object) = &mut unsigned {
		object.retain(|key, _| !PRIVATE_UNSIGNED.contains(&key.as_str()));
	}

	unsigned
}

fn sync_unsigned<E: Event>(event: &E, now: Option<u64>) -> Option<CanonicalJsonValue> {
	sticky_unsigned(parsed_unsigned(event), event, now)
}

fn parsed_unsigned<E: Event>(event: &E) -> Option<CanonicalJsonValue> {
	event
		.unsigned()
		.and_then(|unsigned| parsed(event, "unsigned", unsigned))
		.map(name_target)
}

/// Copies the target of the redaction in `redacted_because`, as `copy` does for
/// a redaction served on its own.
///
/// Clients of either age then find `redacts`, at the top level or in the
/// content. The stored copy has it only where its room version puts it.
fn name_target(mut unsigned: CanonicalJsonValue) -> CanonicalJsonValue {
	if let CanonicalJsonValue::Object(object) = &mut unsigned
		&& let Some(CanonicalJsonValue::Object(redaction)) = object.get_mut("redacted_because")
	{
		*redaction = copy_stored(take(redaction));
	}

	unsigned
}

/// Parses an event field as canonical JSON.
///
/// One that cannot is logged and left out, so the event is still served.
fn parsed<E: Event>(event: &E, field: &str, raw: &RawJsonValue) -> Option<CanonicalJsonValue> {
	from_str(raw.get())
		.inspect_err(|error| warn_omitted(event, field, error))
		.ok()
}

// A remote event can cause this on demand, with nothing for an operator to fix.
fn warn_omitted<E: Event, Reason: Display>(event: &E, field: &str, reason: Reason) {
	debug_warn!(event_id = %event.event_id(), field, %reason, "Omitting unreadable event data.");
}

/// Sets MSC4354's remaining sticky time in a copy of `unsigned`, for the event
/// and for each event copy nested there.
///
/// A copy that is not sticky at the instant keeps no remaining time, even one
/// written when it was formatted earlier. Without an instant only a sticky
/// event reads the clock, so formatting any other event costs nothing extra.
fn sticky_unsigned<E: Event>(
	unsigned: Option<CanonicalJsonValue>,
	event: &E,
	now: Option<u64>,
) -> Option<CanonicalJsonValue> {
	let clock = || now.unwrap_or_else(now_millis);
	let unsigned = unsigned.map(|unsigned| {
		NESTED_EVENTS
			.iter()
			.fold(unsigned, |unsigned, path| nested_ttl(unsigned, path, clock))
	});

	let ttl = event
		.sticky()
		.and_then(|_| event.sticky_remaining(clock()));

	with_ttl(unsigned, ttl)
}

/// Sets the sticky object and the remaining sticky time of the event copy at
/// `path`, each under both of its names.
///
/// The copy may hold only the name its sender signed. It was stored without
/// its `unsigned`, so the time is computed from its own timestamp and sticky
/// object at format time.
fn nested_ttl<C>(mut unsigned: CanonicalJsonValue, path: &[&str], clock: C) -> CanonicalJsonValue
where
	C: Fn() -> u64,
{
	let nested = path
		.iter()
		.try_fold(&mut unsigned, |value, field| value.as_object_mut()?.get_mut(*field));

	if let Some(CanonicalJsonValue::Object(event)) = nested {
		let sticky = nested_duration(event).and_then(duration_object);
		let ttl = sticky
			.as_ref()
			.and_then(|_| nested_remaining(event, clock()));

		if let Some(sticky) = sticky {
			insert_under(event, [STICKY_KEY, STICKY_UNSTABLE_KEY], sticky);
		}

		if let Some(nested_unsigned) = with_ttl(event.remove("unsigned"), ttl) {
			event.insert("unsigned".into(), nested_unsigned);
		}
	}

	unsigned
}

fn insert_under(
	object: &mut CanonicalJsonObject,
	[first, second]: [&str; 2],
	value: CanonicalJsonValue,
) {
	object.extend([(first.into(), value.clone()), (second.into(), value)]);
}

fn with_ttl(
	unsigned: Option<CanonicalJsonValue>,
	ttl: Option<u64>,
) -> Option<CanonicalJsonValue> {
	match ttl {
		| None => unsigned.map(remove_ttl),
		| Some(ttl) => Some(insert_ttl(unsigned.unwrap_or_else(empty_object), ttl)),
	}
}

fn insert_ttl(mut unsigned: CanonicalJsonValue, ttl: u64) -> CanonicalJsonValue {
	if let CanonicalJsonValue::Object(object) = &mut unsigned
		&& let Ok(ttl) = Int::try_from(ttl)
	{
		insert_under(object, [STICKY_TTL_KEY, STICKY_TTL_UNSTABLE_KEY], ttl.into());
	}

	unsigned
}

fn remove_ttl(mut unsigned: CanonicalJsonValue) -> CanonicalJsonValue {
	if let CanonicalJsonValue::Object(object) = &mut unsigned {
		object.remove(STICKY_TTL_KEY);
		object.remove(STICKY_TTL_UNSTABLE_KEY);
	}

	unsigned
}

fn empty_object() -> CanonicalJsonValue { CanonicalJsonValue::Object(CanonicalJsonObject::new()) }

impl<E: Event> From<Owned<E>> for Raw<AnyTimelineEvent> {
	fn from(Owned(event, now): Owned<E>) -> Self { Ref(&event, now).into() }
}

impl<'a, E: Event> From<Ref<'a, E>> for Raw<AnyTimelineEvent> {
	fn from(Ref(event, now): Ref<'a, E>) -> Self {
		let (redacts, content) = copy(event);
		let members: [JsonMember<_>; _] = [
			("content", parsed(event, "content", content.json())),
			("event_id", Some(event.event_id().as_str().into())),
			(STICKY_UNSTABLE_KEY, sticky_object(event)),
			("origin_server_ts", Some(event.origin_server_ts().get().into())),
			("redacts", redacts.map(|e| e.as_str().into())),
			("room_id", Some(event.room_id().as_str().into())),
			("sender", Some(event.sender().as_str().into())),
			("state_key", event.state_key().map(Into::into)),
			(STICKY_KEY, sticky_object(event)),
			("type", Some(event.event_type().to_string().into())),
			("unsigned", room_unsigned(event, now)),
		];

		to_raw_value(&JsonMembers(&members))
			.map(Self::from_json)
			.expect("Failed to serialize Event value")
	}
}

/// Copies the event's `unsigned` for a room format, naming the room on each
/// bundled event and adding the remaining sticky time.
///
/// A bundled event shares the room of the event bundling it, and one that
/// already names a room keeps it.
fn room_unsigned<E: Event>(event: &E, now: Option<u64>) -> Option<CanonicalJsonValue> {
	let room_id = event.room_id();
	let unsigned = parsed_unsigned(event).map(|unsigned| {
		ROOM_BUNDLES
			.iter()
			.fold(unsigned, |unsigned, path| name_room(unsigned, path, room_id))
	});

	sticky_unsigned(unsigned, event, now)
}

fn name_room(
	mut unsigned: CanonicalJsonValue,
	path: &[&str],
	room_id: &RoomId,
) -> CanonicalJsonValue {
	let bundled = path
		.iter()
		.try_fold(&mut unsigned, |value, field| value.as_object_mut()?.get_mut(*field));

	if let Some(CanonicalJsonValue::Object(event)) = bundled {
		event
			.entry("room_id".into())
			.or_insert_with(|| room_id.as_str().into());
	}

	unsigned
}

impl<E: Event> From<Owned<E>> for Raw<AnyMessageLikeEvent> {
	fn from(Owned(event, now): Owned<E>) -> Self { Ref(&event, now).into() }
}

impl<'a, E: Event> From<Ref<'a, E>> for Raw<AnyMessageLikeEvent> {
	fn from(Ref(event, now): Ref<'a, E>) -> Self {
		let (redacts, content) = copy(event);
		let members: [JsonMember<_>; _] = [
			("content", parsed(event, "content", content.json())),
			("event_id", Some(event.event_id().as_str().into())),
			(STICKY_UNSTABLE_KEY, sticky_object(event)),
			("origin_server_ts", Some(event.origin_server_ts().get().into())),
			("redacts", redacts.map(|e| e.as_str().into())),
			("room_id", Some(event.room_id().as_str().into())),
			("sender", Some(event.sender().as_str().into())),
			("state_key", event.state_key().map(Into::into)),
			(STICKY_KEY, sticky_object(event)),
			("type", Some(event.event_type().to_string().into())),
			("unsigned", room_unsigned(event, now)),
		];

		to_raw_value(&JsonMembers(&members))
			.map(Self::from_json)
			.expect("Failed to serialize Event value")
	}
}

impl<E: Event> From<Owned<E>> for Raw<AnySyncMessageLikeEvent> {
	fn from(Owned(event, now): Owned<E>) -> Self { Ref(&event, now).into() }
}

impl<'a, E: Event> From<Ref<'a, E>> for Raw<AnySyncMessageLikeEvent> {
	fn from(Ref(event, now): Ref<'a, E>) -> Self {
		let (redacts, content) = copy(event);
		let members: [JsonMember<_>; _] = [
			("content", parsed(event, "content", content.json())),
			("event_id", Some(event.event_id().as_str().into())),
			(STICKY_UNSTABLE_KEY, sticky_object(event)),
			("origin_server_ts", Some(event.origin_server_ts().get().into())),
			("redacts", redacts.map(|e| e.as_str().into())),
			("sender", Some(event.sender().as_str().into())),
			("state_key", event.state_key().map(Into::into)),
			(STICKY_KEY, sticky_object(event)),
			("type", Some(event.event_type().to_string().into())),
			("unsigned", sync_unsigned(event, now)),
		];

		to_raw_value(&JsonMembers(&members))
			.map(Self::from_json)
			.expect("Failed to serialize Event value")
	}
}

impl<E: Event> From<Owned<E>> for Raw<AnyStateEvent> {
	fn from(Owned(event, now): Owned<E>) -> Self { Ref(&event, now).into() }
}

impl<'a, E: Event> From<Ref<'a, E>> for Raw<AnyStateEvent> {
	fn from(Ref(event, now): Ref<'a, E>) -> Self {
		let members: [JsonMember<_>; _] = [
			("content", parsed(event, "content", event.content())),
			("event_id", Some(event.event_id().as_str().into())),
			(STICKY_UNSTABLE_KEY, sticky_object(event)),
			("origin_server_ts", Some(event.origin_server_ts().get().into())),
			("room_id", Some(event.room_id().as_str().into())),
			("sender", Some(event.sender().as_str().into())),
			("state_key", event.state_key().map(Into::into)),
			(STICKY_KEY, sticky_object(event)),
			("type", Some(event.event_type().to_string().into())),
			("unsigned", sync_unsigned(event, now)),
		];

		to_raw_value(&JsonMembers(&members))
			.map(Self::from_json)
			.expect("Failed to serialize Event value")
	}
}

impl<E: Event> From<Owned<E>> for Raw<AnySyncStateEvent> {
	fn from(Owned(event, now): Owned<E>) -> Self { Ref(&event, now).into() }
}

impl<'a, E: Event> From<Ref<'a, E>> for Raw<AnySyncStateEvent> {
	fn from(Ref(event, now): Ref<'a, E>) -> Self {
		let members: [JsonMember<_>; _] = [
			("content", parsed(event, "content", event.content())),
			("event_id", Some(event.event_id().as_str().into())),
			(STICKY_UNSTABLE_KEY, sticky_object(event)),
			("origin_server_ts", Some(event.origin_server_ts().get().into())),
			("sender", Some(event.sender().as_str().into())),
			("state_key", event.state_key().map(Into::into)),
			(STICKY_KEY, sticky_object(event)),
			("type", Some(event.event_type().to_string().into())),
			("unsigned", sync_unsigned(event, now)),
		];

		to_raw_value(&JsonMembers(&members))
			.map(Self::from_json)
			.expect("Failed to serialize Event value")
	}
}

impl<E: Event> From<Owned<E>> for Raw<AnyStrippedStateEvent> {
	fn from(Owned(event, now): Owned<E>) -> Self { Ref(&event, now).into() }
}

impl<'a, E: Event> From<Ref<'a, E>> for Raw<AnyStrippedStateEvent> {
	fn from(Ref(event, _): Ref<'a, E>) -> Self {
		let members: [JsonMember<_>; _] = [
			("content", parsed(event, "content", event.content())),
			("sender", Some(event.sender().as_str().into())),
			("state_key", event.state_key().map(Into::into)),
			("type", Some(event.event_type().to_string().into())),
		];

		to_raw_value(&JsonMembers(&members))
			.map(Self::from_json)
			.expect("Failed to serialize Event value")
	}
}

impl<E: Event> From<Owned<E>> for Raw<HierarchySpaceChildEvent> {
	fn from(Owned(event, now): Owned<E>) -> Self { Ref(&event, now).into() }
}

impl<'a, E: Event> From<Ref<'a, E>> for Raw<HierarchySpaceChildEvent> {
	fn from(Ref(event, _): Ref<'a, E>) -> Self {
		let members: [JsonMember<_>; _] = [
			("content", parsed(event, "content", event.content())),
			("origin_server_ts", Some(event.origin_server_ts().get().into())),
			("sender", Some(event.sender().as_str().into())),
			("state_key", event.state_key().map(Into::into)),
			("type", Some(event.event_type().to_string().into())),
		];

		to_raw_value(&JsonMembers(&members))
			.map(Self::from_json)
			.expect("Failed to serialize Event value")
	}
}

impl<E: Event> From<Owned<E>> for Raw<StateEvent<RoomMemberEventContent>> {
	fn from(Owned(event, now): Owned<E>) -> Self { Ref(&event, now).into() }
}

impl<'a, E: Event> From<Ref<'a, E>> for Raw<StateEvent<RoomMemberEventContent>> {
	fn from(Ref(event, now): Ref<'a, E>) -> Self {
		let members: [JsonMember<_>; _] = [
			("content", parsed(event, "content", event.content())),
			("event_id", Some(event.event_id().as_str().into())),
			(STICKY_UNSTABLE_KEY, sticky_object(event)),
			("origin_server_ts", Some(event.origin_server_ts().get().into())),
			("redacts", event.redacts().map(|e| e.as_str().into())),
			("room_id", Some(event.room_id().as_str().into())),
			("sender", Some(event.sender().as_str().into())),
			("state_key", event.state_key().map(Into::into)),
			(STICKY_KEY, sticky_object(event)),
			("type", Some(event.event_type().to_string().into())),
			("unsigned", sync_unsigned(event, now)),
		];

		to_raw_value(&JsonMembers(&members))
			.map(Self::from_json)
			.expect("Failed to serialize Event value")
	}
}
