use ruma::{
	CanonicalJsonObject, CanonicalJsonValue, ID_MAX_BYTES, RoomId, int,
	room_version_rules::EventFormatRules,
};
use serde::Serialize;
use tuwunel_core::{Err, Result, err, utils::json::serialized_len};

use super::super::{MAX_AUTH_EVENTS, MAX_PDU_BYTES, MAX_PREV_EVENTS, Pdu};

/// Verifies that a parsed PDU belongs to the expected room.
///
/// The comparison uses the room ID retained in the stored representation. A
/// mismatch is reported as an invalid request parameter.
pub fn check_room_id(pdu: &Pdu, room_id: &RoomId) -> Result {
	if pdu.room_id != room_id {
		return Err!(Request(InvalidParam(error!(
			pdu_event_id = ?pdu.event_id,
			pdu_room_id = ?pdu.room_id,
			?room_id,
			"Event in wrong room",
		))));
	}

	Ok(())
}

/// Check that the given canonicalized PDU respects the event format of the room
/// version and the [size limits] from the Matrix specification.
///
/// This is part of the [checks performed on receipt of a PDU].
///
/// This checks the following and enforces their size limits:
///
/// * Full PDU
/// * `sender`
/// * `room_id`
/// * `type`
/// * `content`
/// * `event_id`
/// * `state_key`
/// * `prev_events`
/// * `auth_events`
/// * `depth`
///
/// Returns an `Err(_)` if the JSON is malformed or if the PDU doesn't pass the
/// checks.
///
/// [size limits]: https://spec.matrix.org/latest/client-server-api/#size-limits
/// [checks performed on receipt of a PDU]: https://spec.matrix.org/latest/server-server-api/#checks-performed-on-receipt-of-a-pdu
pub fn check_rules(pdu: &CanonicalJsonObject, rules: &EventFormatRules) -> Result {
	check_size(pdu)?;
	check_fields(pdu, rules)
}

/// Checks the canonical byte limit on a complete federation event including signatures.
///
/// Measure received objects before any field is discarded or restored.
pub fn check_size<T: Serialize>(pdu: &T) -> Result {
	let len = serialized_len(pdu)
		.map_err(|e| err!(Request(BadJson("Failed to serialize canonical JSON: {e}"))))?;

	if len > MAX_PDU_BYTES {
		return Err!(Request(TooLarge("PDU is larger than maximum of {MAX_PDU_BYTES} bytes")));
	}

	Ok(())
}

/// Checks individual fields after normalization, without measuring storage bytes.
///
/// Callers admitting new events must check the complete federation size separately.
pub fn check_fields(pdu: &CanonicalJsonObject, rules: &EventFormatRules) -> Result {
	// Check the presence, type and length of the `type` field.
	let event_type = extract_required_string_field(pdu, "type")?;

	check_content(pdu)?;

	// Check the presence, type and length of the `sender` field.
	extract_required_string_field(pdu, "sender")?;

	// Check the presence, type and length of the `room_id` field.
	let room_id = (event_type != "m.room.create" || rules.require_room_create_room_id)
		.then(|| extract_required_string_field(pdu, "room_id"))
		.transpose()?;

	// Check the presence, type and length of the `event_id` field.
	if rules.require_event_id {
		extract_required_string_field(pdu, "event_id")?;
	}

	// Check the type and length of the `state_key` field.
	extract_optional_string_field(pdu, "state_key")?;

	// Check the presence, type and length of the `prev_events` field.
	extract_required_array_field(pdu, "prev_events", MAX_PREV_EVENTS)?;

	// Check the presence, type and length of the `auth_events` field.
	let auth_events = extract_required_array_field(pdu, "auth_events", MAX_AUTH_EVENTS)?;

	// Stored events of versions 1 and 2 may hold the bare IDs of an earlier release.
	if !rules.require_event_id {
		check_references(pdu, rules)?;
	}

	// Only a create event may omit its room ID, and it has no auth events.
	if !rules.allow_room_create_in_auth_events
		&& let Some(room_id) = room_id
	{
		check_create_unreferenced(auth_events, room_id)?;
	}

	// Check the presence, type and value of the `depth` field.
	match pdu.get("depth") {
		| Some(CanonicalJsonValue::Integer(value)) =>
			if *value < int!(0) {
				return Err!(Request(InvalidParam(
					"invalid `depth` field in PDU: cannot be a negative integer"
				)));
			},
		| Some(value) => {
			return Err!(Request(InvalidParam(
				"unexpected format of `depth` field in PDU: expected integer, got {value:?}"
			)));
		},
		| None => return Err!(Request(InvalidParam("missing `depth` field in PDU"))),
	}

	Ok(())
}

fn check_content(pdu: &CanonicalJsonObject) -> Result {
	match pdu.get("content") {
		| Some(CanonicalJsonValue::Object(_)) => Ok(()),
		| Some(_) => Err!(Request(InvalidParam(
			"unexpected format of `content` field in PDU: expected object"
		))),
		| None => Err!(Request(InvalidParam("missing `content` field in PDU"))),
	}
}

/// Refuses event references of another JSON type than their room version sends.
///
/// Versions 1 and 2 send each as an array of the event's ID and its hashes,
/// later versions as a string, the ID alone. What an array holds is not checked
/// here, and a field that is missing or not an array is left to `check_fields`.
pub fn check_references(pdu: &CanonicalJsonObject, rules: &EventFormatRules) -> Result {
	let paired = rules.require_event_id;
	let expected = if paired { "array" } else { "string" };
	let misshapen = |reference: &&CanonicalJsonValue| match paired {
		| true => reference.as_array().is_none(),
		| false => reference.as_str().is_none(),
	};

	for field in ["prev_events", "auth_events"] {
		if let Some(value) = pdu
			.get(field)
			.and_then(CanonicalJsonValue::as_array)
			.into_iter()
			.flatten()
			.find(misshapen)
		{
			return Err!(Request(InvalidParam(
				"unexpected format of array item in `{field}` field in PDU: expected \
				 {expected}, got {value:?}"
			)));
		}
	}

	Ok(())
}

fn check_create_unreferenced<'a, I>(auth_events: I, room_id: &str) -> Result
where
	I: IntoIterator<Item = &'a CanonicalJsonValue>,
{
	let create_hash = <&RoomId>::try_from(room_id)
		.map_err(|e| err!("invalid `room_id` field in PDU: {e}"))?
		.strip_sigil();

	for event_id in auth_events
		.into_iter()
		.filter_map(CanonicalJsonValue::as_str)
	{
		let reference_hash = event_id.strip_prefix('$').ok_or_else(|| {
			err!(Request(InvalidParam(
				"unexpected format of array item in `auth_events` field in PDU: string not \
				 beginning with the `$` sigil"
			)))
		})?;

		if reference_hash == create_hash {
			return Err!(Request(InvalidParam(
				"invalid `auth_events` field in PDU: cannot contain the `m.room.create` event ID"
			)));
		}
	}

	Ok(())
}

/// Extract the optional string field with the given name from the given
/// canonical JSON object.
///
/// Returns `Ok(Some(value))` if the field is present and a valid string,
/// `Ok(None)` if the field is missing and `Err(_)` if the field is not a string
/// or its length is bigger than [`ID_MAX_BYTES`].
fn extract_optional_string_field<'a>(
	object: &'a CanonicalJsonObject,
	field: &'a str,
) -> Result<Option<&'a String>> {
	match object.get(field) {
		| Some(CanonicalJsonValue::String(value)) =>
			if value.len() > ID_MAX_BYTES {
				Err!(Request(TooLarge(
					"invalid `{field}` field in PDU: string length is larger than maximum of \
					 {ID_MAX_BYTES} bytes"
				)))
			} else {
				Ok(Some(value))
			},

		| Some(value) => Err!(Request(InvalidParam(
			"unexpected format of `{field}` field in PDU: expected string, got {value:?}"
		))),

		| None => Ok(None),
	}
}

/// Extract the required string field with the given name from the given
/// canonical JSON object.
///
/// Returns `Ok(value)` if the field is present and a valid string and `Err(_)`
/// if the field is missing, not a string or its length is bigger than
/// [`ID_MAX_BYTES`].
fn extract_required_string_field<'a>(
	object: &'a CanonicalJsonObject,
	field: &'a str,
) -> Result<&'a String> {
	extract_optional_string_field(object, field)?
		.ok_or_else(|| err!(Request(InvalidParam("missing `{field}` field in PDU"))))
}

/// Extract the required array field with the given name from the given
/// canonical JSON object.
///
/// Returns `Ok(value)` if the field is present and a valid array or `Err(_)` if
/// the field is missing, not an array or its length is bigger than the given
/// value.
fn extract_required_array_field<'a>(
	object: &'a CanonicalJsonObject,
	field: &'a str,
	max_len: usize,
) -> Result<&'a [CanonicalJsonValue]> {
	match object.get(field) {
		| Some(CanonicalJsonValue::Array(value)) =>
			if value.len() > max_len {
				Err!(Request(TooLarge(
					"invalid `{field}` field in PDU: array length is larger than maximum of \
					 {max_len}"
				)))
			} else {
				Ok(value)
			},

		| Some(value) => Err!(Request(InvalidParam(
			"unexpected format of `{field}` field in PDU: expected array, got {value:?}"
		))),

		| None => Err!(Request(InvalidParam("missing `{field}` field in PDU"))),
	}
}

#[cfg(test)]
mod tests {
	use std::iter::repeat_n;

	use ruma::{
		CanonicalJsonObject, CanonicalJsonValue, RoomVersionId, api::error::ErrorKind, event_id,
		int, room_id, room_version_rules::EventFormatRules,
	};
	use serde_json::{from_value as from_json_value, json, to_string as to_json_string};

	use super::{Pdu, check_rules as check_pdu_format};

	/// Construct a PDU valid for the event format of room v1.
	fn pdu_v1() -> CanonicalJsonObject {
		let pdu = json!({
			"auth_events": [
				[
					"$af232176:example.org",
					{ "sha256": "abase64encodedsha256hashshouldbe43byteslong" },
				],
			],
			"content": {
				"key": "value",
			},
			"depth": 12,
			"event_id": "$a4ecee13e2accdadf56c1025:example.com",
			"hashes": {
				"sha256": "thishashcoversallfieldsincasethisisredacted"
			},
			"origin_server_ts": 1_838_188_000,
			"prev_events": [
				[
					"$af232176:example.org",
					{ "sha256": "abase64encodedsha256hashshouldbe43byteslong" }
				],
			],
			"room_id": "!UcYsUzyxTGDxLBEvLy:example.org",
			"sender": "@alice:example.com",
			"signatures": {
				"example.com": {
					"ed25519:key_version": "these86bytesofbase64signaturecoveressentialfieldsincludinghashessocancheckredactedpdus",
				},
			},
			"type": "m.room.message",
			"unsigned": {
				"age": 4612,
			},
		});

		from_json_value(pdu).unwrap()
	}

	/// Construct a PDU valid for the event format of room v3.
	fn pdu_v3() -> CanonicalJsonObject {
		let pdu = json!({
			"auth_events": [
				"$base64encodedeventid",
				"$adifferenteventid",
			],
			"content": {
				"key": "value",
			},
			"depth": 12,
			"hashes": {
				"sha256": "thishashcoversallfieldsincasethisisredacted",
			},
			"origin_server_ts": 1_838_188_000,
			"prev_events": [
				"$base64encodedeventid",
				"$adifferenteventid",
			],
			"redacts": "$some/old+event",
			"room_id": "!UcYsUzyxTGDxLBEvLy:example.org",
			"sender": "@alice:example.com",
			"signatures": {
				"example.com": {
					"ed25519:key_version": "these86bytesofbase64signaturecoveressentialfieldsincludinghashessocancheckredactedpdus",
				},
			},
			"type": "m.room.message",
			"unsigned": {
				"age": 4612,
			}
		});

		from_json_value(pdu).unwrap()
	}

	/// Construct an `m.room.create` PDU valid for the event format of
	/// `org.matrix.hydra.11`.
	fn room_create_hydra() -> CanonicalJsonObject {
		let pdu = json!({
			"auth_events": [],
			"content": {
				"room_version": "org.matrix.hydra.11",
			},
			"depth": 1,
			"hashes": {
				"sha256": "thishashcoversallfieldsincasethisisredacted",
			},
			"origin_server_ts": 1_838_188_000,
			"prev_events": [],
			"sender": "@alice:example.com",
			"signatures": {
				"example.com": {
					"ed25519:key_version": "these86bytesofbase64signaturecoveressentialfieldsincludinghashessocancheckredactedpdus",
				},
			},
			"type": "m.room.create",
			"unsigned": {
				"age": 4612,
			}
		});

		from_json_value(pdu).unwrap()
	}

	/// Construct a PDU valid for the event format of `org.matrix.hydra.11`.
	fn pdu_hydra() -> CanonicalJsonObject {
		let pdu = json!({
			"auth_events": [
				"$base64encodedeventid",
				"$adifferenteventid",
			],
			"content": {
				"key": "value",
			},
			"depth": 12,
			"hashes": {
				"sha256": "thishashcoversallfieldsincasethisisredacted",
			},
			"origin_server_ts": 1_838_188_000,
			"prev_events": [
				"$base64encodedeventid",
			],
			"room_id": "!roomcreatereferencehash",
			"sender": "@alice:example.com",
			"signatures": {
				"example.com": {
					"ed25519:key_version": "these86bytesofbase64signaturecoveressentialfieldsincludinghashessocancheckredactedpdus",
				},
			},
			"type": "m.room.message",
			"unsigned": {
				"age": 4612,
			}
		});

		from_json_value(pdu).unwrap()
	}

	#[test]
	fn check_pdu_format_valid_v1() {
		check_pdu_format(&pdu_v1(), &EventFormatRules::V1).unwrap();
	}

	#[test]
	fn check_pdu_format_valid_v3() {
		check_pdu_format(&pdu_v3(), &EventFormatRules::V3).unwrap();
	}

	#[test]
	fn check_pdu_format_pdu_too_big() {
		// Add a lot of data in the content to reach MAX_PDU_SIZE.
		let mut pdu = pdu_v3();
		let content = pdu
			.get_mut("content")
			.unwrap()
			.as_object_mut()
			.unwrap();

		let long_string = repeat_n('a', 66_000).collect::<String>();
		content.insert("big_data".into(), long_string.into());
		check_pdu_format(&pdu, &EventFormatRules::V3).unwrap_err();
	}

	#[test]
	fn federation_size_before_normalization() {
		let room = room_id!("!UcYsUzyxTGDxLBEvLy:example.org");
		let id = event_id!("$1234567890123456789012345678901234567890123");
		let size = |pdu: &CanonicalJsonObject| to_json_string(pdu).unwrap().len();
		let sized = |mut pdu: CanonicalJsonObject, len: usize| {
			let content =
				|pad| CanonicalJsonValue::Object([("key".into(), "a".repeat(pad).into())].into());

			pdu.remove("unsigned");
			pdu.insert("content".into(), content(0));
			let pad = len.checked_sub(size(&pdu)).unwrap();

			pdu.insert("content".into(), content(pad));
			assert_eq!(size(&pdu), len);
			pdu
		};

		let rules = RoomVersionId::V3.rules().unwrap();
		let parse = |len| Pdu::from_object_federation(room, id, sized(pdu_v3(), len), &rules);
		let (event, stored) = parse(65_536).unwrap();

		assert_eq!(event.event_id, id);
		assert_eq!(size(&stored), 65_594);
		assert_eq!(parse(65_537).unwrap_err().kind(), ErrorKind::TooLarge);

		let legacy = sized(pdu_v1(), 65_537);
		let rules = RoomVersionId::V1.rules().unwrap();
		let id = event_id!("$a4ecee13e2accdadf56c1025:example.com");
		let error = Pdu::from_object_federation(room, id, legacy, &rules).unwrap_err();

		assert_eq!(error.kind(), ErrorKind::TooLarge);
	}

	#[test]
	fn check_pdu_format_pdu_size_limit() {
		// The spec bounds the complete event at 65536 bytes, inclusive.
		check_pdu_format(&pdu_v3_sized(65_536), &EventFormatRules::V3).unwrap();

		let error = check_pdu_format(&pdu_v3_sized(65_537), &EventFormatRules::V3).unwrap_err();

		assert_eq!(error.kind(), ErrorKind::TooLarge, "{error}");
	}

	/// Construct a v3 PDU whose canonical JSON is exactly `len` bytes.
	///
	/// `len` counts the whole serialized event, signatures included; the padding
	/// is sized against an unpadded copy to reach it.
	fn pdu_v3_sized(len: usize) -> CanonicalJsonObject {
		let unpadded = to_json_string(&pdu_v3_padded(0)).unwrap().len();
		let pdu = pdu_v3_padded(len.checked_sub(unpadded).unwrap());

		assert_eq!(to_json_string(&pdu).unwrap().len(), len);
		pdu
	}

	/// Construct a v3 PDU carrying `pad` bytes of padding in its content.
	///
	/// `pad` counts the padding string alone, not the serialized event.
	fn pdu_v3_padded(pad: usize) -> CanonicalJsonObject {
		let mut pdu = pdu_v3();

		pdu.get_mut("content")
			.and_then(CanonicalJsonValue::as_object_mut)
			.unwrap()
			.insert("big_data".into(), "a".repeat(pad).into());

		pdu
	}

	#[test]
	fn check_pdu_format_fields_missing() {
		for field in &[
			"event_id",
			"sender",
			"room_id",
			"type",
			"content",
			"prev_events",
			"auth_events",
			"depth",
		] {
			let mut pdu = pdu_v1();
			pdu.remove(*field).unwrap();
			check_pdu_format(&pdu, &EventFormatRules::V1).unwrap_err();
		}
	}

	#[test]
	fn check_pdu_format_content_wrong_format() {
		for content in [json!("text"), json!(5), json!(true), json!(null), json!([{}])] {
			let mut pdu = pdu_v3();

			pdu.insert("content".into(), from_json_value(content).unwrap());

			let error = check_pdu_format(&pdu, &EventFormatRules::V3).unwrap_err();

			assert_eq!(error.kind(), ErrorKind::InvalidParam, "{error}");
		}
	}

	#[test]
	fn check_pdu_format_strings_too_big() {
		for field in &["event_id", "sender", "room_id", "type", "state_key"] {
			let mut pdu = pdu_v1();
			let value = repeat_n('a', 300).collect::<String>();
			pdu.insert((*field).into(), value.into());
			check_pdu_format(&pdu, &EventFormatRules::V1).unwrap_err();
		}
	}

	#[test]
	fn check_pdu_format_strings_wrong_format() {
		for field in &["event_id", "sender", "room_id", "type", "state_key"] {
			let mut pdu = pdu_v1();
			pdu.insert((*field).into(), true.into());
			check_pdu_format(&pdu, &EventFormatRules::V1).unwrap_err();
		}
	}

	#[test]
	fn check_pdu_format_arrays_too_big() {
		for field in &["prev_events", "auth_events"] {
			let mut pdu = pdu_v3();
			let value: Vec<_> =
				repeat_n(CanonicalJsonValue::from("$eventid".to_owned()), 30).collect();

			pdu.insert((*field).into(), value.into());
			check_pdu_format(&pdu, &EventFormatRules::V3).unwrap_err();
		}
	}

	#[test]
	fn check_pdu_format_references_with_hashes() {
		for field in ["prev_events", "auth_events"] {
			let hashes: CanonicalJsonObject = [("sha256".into(), "hash".into())].into();
			let reference: CanonicalJsonValue = vec!["$eventid".into(), hashes.into()].into();
			let references: CanonicalJsonValue = vec![reference].into();

			let mut legacy = pdu_v1();

			legacy.insert(field.into(), references.clone());
			check_pdu_format(&legacy, &EventFormatRules::V1).expect("legacy reference");

			let bare: CanonicalJsonValue = vec!["$eventid".into()].into();

			legacy.insert(field.into(), bare);
			check_pdu_format(&legacy, &EventFormatRules::V1).expect("stored without hashes");

			let mut pdu = pdu_v3();

			pdu.insert(field.into(), references);
			check_pdu_format(&pdu, &EventFormatRules::V3).unwrap_err();
		}
	}

	#[test]
	fn check_pdu_format_arrays_wrong_format() {
		for field in &["prev_events", "auth_events"] {
			let mut pdu = pdu_v3();
			pdu.insert((*field).into(), true.into());
			check_pdu_format(&pdu, &EventFormatRules::V3).unwrap_err();
		}
	}

	#[test]
	fn check_pdu_format_negative_depth() {
		let mut pdu = pdu_v3();
		pdu.insert("depth".into(), int!(-1).into())
			.unwrap();

		check_pdu_format(&pdu, &EventFormatRules::V3).unwrap_err();
	}

	#[test]
	fn check_pdu_format_depth_wrong_format() {
		let mut pdu = pdu_v3();
		pdu.insert("depth".into(), true.into());
		check_pdu_format(&pdu, &EventFormatRules::V3).unwrap_err();
	}

	#[test]
	fn check_pdu_format_valid_room_create_hydra() {
		let pdu = room_create_hydra();
		check_pdu_format(&pdu, &EventFormatRules::V12).unwrap();
	}

	#[test]
	fn check_pdu_format_valid_hydra() {
		let pdu = pdu_hydra();
		check_pdu_format(&pdu, &EventFormatRules::V12).unwrap();
	}

	#[test]
	fn check_pdu_format_hydra_with_room_create() {
		let mut pdu = pdu_hydra();
		pdu.get_mut("auth_events")
			.unwrap()
			.as_array_mut()
			.unwrap()
			.push("$roomcreatereferencehash".to_owned().into());

		check_pdu_format(&pdu, &EventFormatRules::V12).unwrap_err();
	}
}
