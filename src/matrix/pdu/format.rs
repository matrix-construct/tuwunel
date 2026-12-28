pub(super) mod check;
#[cfg(test)]
pub(super) mod tests;

use std::borrow::Cow;

use ruma::{
	CanonicalJsonObject, CanonicalJsonValue, EventId, RoomId, RoomVersionId, ServerName,
	room_version_rules::{EventsReferenceFormatVersion, RoomVersionRules},
};
use serde::{Serialize, Serializer};
use tuwunel_core::{Err, Result, extract_variant, is_equal_to};

use self::check::check_size;
use crate::room_version::rules as room_version_rules;

struct Outgoing<'a> {
	event: &'a CanonicalJsonObject,
	omit_event: bool,
	omit_room: bool,
}

/// Containers one field of an event may nest inside a signed transaction.
///
/// Signing parses the whole body, where an event's fields sit three containers
/// deep, and the parser stops at 127.
const SIGNED_NESTING: usize = 124;

/// Containers an event's unsigned data may nest for the event to be parsed.
///
/// The event is a container itself, and the parser stops at 127.
const UNSIGNED_NESTING: usize = 126;

/// Converts a stored PDU object to its federation wire representation.
///
/// Unsigned data is never sent: the signatures do not cover it, no peer reads
/// the fields stored there, and they hold server aggregates such as a thread's
/// newest reply. Room-version rules select the fields and event-reference shape
/// sent to peers. When rules are unavailable, the event ID is removed without
/// rewriting event references.
#[must_use]
pub fn into_outgoing_federation(
	mut pdu_json: CanonicalJsonObject,
	room_version: &RoomVersionId,
) -> CanonicalJsonObject {
	pdu_json.remove("unsigned");

	let Ok(room_rules) = room_version_rules(room_version) else {
		pdu_json.remove("event_id");
		return pdu_json;
	};

	let (omit_event, omit_room) = omitted_ids(&pdu_json, &room_rules);

	if omit_event {
		pdu_json.remove("event_id");
	}

	if omit_room {
		pdu_json.remove("room_id");
	}

	if matches!(room_rules.events_reference_format, EventsReferenceFormatVersion::V1) {
		if let Some(value) = pdu_json.get_mut("auth_events") {
			mutate_outgoing_reference_format(value);
		}
		if let Some(value) = pdu_json.get_mut("prev_events") {
			mutate_outgoing_reference_format(value);
		}
	}

	pdu_json
}

/// Checks the complete signed federation size of an event in its stored form.
///
/// Legacy references need expansion. Modern events can be measured directly
/// through a borrowed view that omits private unsigned data and derived IDs.
pub fn check_local_size(event: &CanonicalJsonObject, version: &RoomVersionId) -> Result {
	let rules = room_version_rules(version)?;

	if matches!(rules.events_reference_format, EventsReferenceFormatVersion::V1) {
		return check_size(&into_outgoing_federation(event.clone(), version));
	}

	let (omit_event, omit_room) = omitted_ids(event, &rules);

	check_size(&Outgoing { event, omit_event, omit_room })
}

/// Refuses a locally built event nested too deeply to send in a transaction.
///
/// Events received from other servers are never held to this, since the rest of
/// the room has accepted them.
pub fn check_local_nesting(event: &CanonicalJsonObject) -> Result {
	if !nests_to_sign(event) {
		return Err!(Request(BadJson(
			"Event content is nested too deeply to send to other servers."
		)));
	}

	Ok(())
}

/// Reports whether a transaction carrying this event can be signed.
///
/// Nesting is all that can stop it, an event being canonical JSON already.
/// Unsigned data is ignored because it is never sent.
#[must_use]
pub fn nests_to_sign(event: &CanonicalJsonObject) -> bool {
	event
		.iter()
		.filter(|(key, _)| *key != "unsigned")
		.all(|(_, value)| nests_within(value, SIGNED_NESTING))
}

/// Returns the form of a row that is stored, which can be read back.
///
/// The server copies other events into a row's unsigned data, where each nests
/// deeper than it did on its own. A container too deep to be parsed there is
/// replaced with `null`, so the copy keeps its shallower fields. Content is left
/// as it is, and a row that needs no cut is borrowed.
#[must_use]
pub fn storable(row: &CanonicalJsonObject) -> Cow<'_, CanonicalJsonObject> {
	let Some(unsigned) = row
		.get("unsigned")
		.filter(|unsigned| !nests_as_unsigned(unsigned))
	else {
		return Cow::Borrowed(row);
	};

	let unsigned = ("unsigned".into(), cut_below(unsigned, UNSIGNED_NESTING));
	let row = row
		.iter()
		.filter(|(key, _)| key.as_str().ne("unsigned"))
		.map(|(key, value)| (key.clone(), value.clone()))
		.chain([unsigned])
		.collect();

	Cow::Owned(row)
}

/// Reports whether an event carrying this unsigned data can be parsed.
///
/// The event is a container around it, which takes one of the parser's levels.
pub(crate) fn nests_as_unsigned(unsigned: &CanonicalJsonValue) -> bool {
	nests_within(unsigned, UNSIGNED_NESTING)
}

fn cut_below(value: &CanonicalJsonValue, levels: usize) -> CanonicalJsonValue {
	let below = levels.saturating_sub(1);

	match value {
		| CanonicalJsonValue::Array(_) | CanonicalJsonValue::Object(_) if levels == 0 =>
			CanonicalJsonValue::Null,
		| CanonicalJsonValue::Array(values) => values
			.iter()
			.map(|value| cut_below(value, below))
			.collect::<Vec<_>>()
			.into(),
		| CanonicalJsonValue::Object(values) => values
			.iter()
			.map(|(key, value)| (key.clone(), cut_below(value, below)))
			.collect::<CanonicalJsonObject>()
			.into(),
		| value => value.clone(),
	}
}

fn nests_within(value: &CanonicalJsonValue, levels: usize) -> bool {
	let below = levels.saturating_sub(1);

	match value {
		| CanonicalJsonValue::Array(_) | CanonicalJsonValue::Object(_) if levels == 0 => false,
		| CanonicalJsonValue::Array(values) => values
			.iter()
			.all(|value| nests_within(value, below)),
		| CanonicalJsonValue::Object(values) => values
			.values()
			.all(|value| nests_within(value, below)),
		| _ => true,
	}
}

fn omitted_ids(event: &CanonicalJsonObject, rules: &RoomVersionRules) -> (bool, bool) {
	(!rules.event_format.require_event_id, omits_room_id(event, rules))
}

/// Whether servers exchange the event without a `room_id`.
///
/// The create event omits it in versions that derive the room ID from its event
/// ID.
#[must_use]
pub fn omits_room_id(event: &CanonicalJsonObject, rules: &RoomVersionRules) -> bool {
	!rules.event_format.require_room_create_room_id
		&& event
			.get("type")
			.and_then(CanonicalJsonValue::as_str)
			.is_some_and(is_equal_to!("m.room.create"))
}

impl Serialize for Outgoing<'_> {
	fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
		let keep = |key: &str| match key {
			| "unsigned" => false,
			| "event_id" => !self.omit_event,
			| "room_id" => !self.omit_room,
			| _ => true,
		};

		serializer.collect_map(self.event.iter().filter(|(key, _)| keep(key)))
	}
}

fn mutate_outgoing_reference_format(value: &mut CanonicalJsonValue) {
	value
		.as_array_mut()
		.into_iter()
		.flatten()
		.for_each(|value| {
			if let Some(event_id) = value.as_str().map(ToOwned::to_owned) {
				*value = CanonicalJsonValue::Array(vec![
					CanonicalJsonValue::String(event_id),
					CanonicalJsonValue::Object([(Default::default(), "".into())].into()),
				]);
			}
		});
}

/// Normalizes a federation PDU object into the stored representation.
///
/// Legacy event-reference tuples are collapsed and omitted room or event IDs
/// are restored from trusted request context. The supplied rules must match the
/// event's room version.
#[must_use]
pub fn from_incoming_federation(
	room_id: &RoomId,
	event_id: &EventId,
	mut pdu_json: CanonicalJsonObject,
	room_rules: &RoomVersionRules,
) -> CanonicalJsonObject {
	if matches!(room_rules.events_reference_format, EventsReferenceFormatVersion::V1) {
		if let Some(value) = pdu_json.get_mut("auth_events") {
			mutate_incoming_reference_format(value);
		}
		if let Some(value) = pdu_json.get_mut("prev_events") {
			mutate_incoming_reference_format(value);
		}
	}

	if omits_room_id(&pdu_json, room_rules) {
		pdu_json
			.entry("room_id".into())
			.or_insert_with(|| CanonicalJsonValue::String(room_id.as_str().into()));
	}

	if !room_rules.event_format.require_event_id {
		pdu_json.insert("event_id".into(), CanonicalJsonValue::String(event_id.into()));
	}

	pdu_json
}

/// Adds one server's signatures to a PDU object.
///
/// Signatures the object already holds are kept, those of this server
/// included, and a held key wins over the same key added. An object without a
/// `signatures` map is returned unchanged.
#[must_use]
pub fn with_server_signatures(
	mut pdu_json: CanonicalJsonObject,
	server: &ServerName,
	signatures: CanonicalJsonObject,
) -> CanonicalJsonObject {
	let Some(CanonicalJsonValue::Object(all)) = pdu_json.get_mut("signatures") else {
		return pdu_json;
	};

	match all.get_mut(server.as_str()) {
		| Some(CanonicalJsonValue::Object(held)) =>
			for (key_id, signature) in signatures {
				held.entry(key_id).or_insert(signature);
			},
		| _ => {
			all.insert(server.as_str().into(), CanonicalJsonValue::Object(signatures));
		},
	}

	pdu_json
}

/// Replaces a PDU object's signatures with one server's.
///
/// Signatures are excluded from the signed bytes, so the result verifies against
/// that server's keys alone, where a verifier would otherwise demand keys for
/// every signer present.
#[must_use]
pub fn with_only_server_signatures(
	mut pdu_json: CanonicalJsonObject,
	server: &ServerName,
	signatures: CanonicalJsonObject,
) -> CanonicalJsonObject {
	let all = [(server.as_str().into(), CanonicalJsonValue::Object(signatures))];

	pdu_json.insert("signatures".into(), CanonicalJsonValue::Object(all.into()));
	pdu_json
}

/// Returns one server's signatures on a PDU object, by key ID.
///
/// There are none when the object has no `signatures` map or holds no object
/// under that server's name.
#[must_use]
pub fn server_signatures<'a>(
	pdu_json: &'a CanonicalJsonObject,
	server: &ServerName,
) -> Option<&'a CanonicalJsonObject> {
	pdu_json
		.get("signatures")
		.and_then(CanonicalJsonValue::as_object)
		.and_then(|all| all.get(server.as_str()))
		.and_then(CanonicalJsonValue::as_object)
}

/// Adds entries to a PDU object's unsigned data.
///
/// The entries extend an existing `unsigned` object, replacing keys it already
/// holds; a missing or malformed `unsigned` is set to them.
#[must_use]
pub fn with_unsigned(
	mut pdu_json: CanonicalJsonObject,
	unsigned: CanonicalJsonObject,
) -> CanonicalJsonObject {
	match pdu_json.get_mut("unsigned") {
		| Some(CanonicalJsonValue::Object(stored)) => stored.extend(unsigned),
		| _ => {
			pdu_json.insert("unsigned".into(), CanonicalJsonValue::Object(unsigned));
		},
	}

	pdu_json
}

fn mutate_incoming_reference_format(value: &mut CanonicalJsonValue) {
	value
		.as_array_mut()
		.into_iter()
		.flat_map(|vec| vec.iter_mut())
		.for_each(|value| {
			let event_id = value
				.as_array()
				.into_iter()
				.find_map(|vec| vec.first())
				.and_then(|val| extract_variant!(val, CanonicalJsonValue::String))
				.cloned()
				.unwrap_or_default();

			*value = CanonicalJsonValue::String(event_id);
		});
}
