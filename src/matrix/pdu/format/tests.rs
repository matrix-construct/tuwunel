use std::borrow::Cow;

use ruma::{
	CanonicalJsonObject, CanonicalJsonValue, RoomVersionId, api::error::ErrorKind, server_name,
};
use serde_json::{Value, from_slice, from_value, json, to_value, to_vec};
use tuwunel_core::{Result, utils::BoolExt};

use super::{
	check_local_nesting, check_local_size, into_outgoing_federation, nests_to_sign, storable,
	with_server_signatures,
};

#[test]
fn added_signatures_join_the_held_ones() {
	let pdu = object(json!({
		"signatures": {
			"origin.example": { "ed25519:a": "origin" },
			"invitee.example": { "ed25519:policy_server": "policy" },
		},
	}));

	let merged = signed(pdu, json!({ "ed25519:b": "invitee" }));
	let expected = json!({
		"origin.example": { "ed25519:a": "origin" },
		"invitee.example": { "ed25519:policy_server": "policy", "ed25519:b": "invitee" },
	});

	assert_eq!(merged["signatures"], expected);
}

#[test]
fn a_held_signature_wins_its_key() {
	let pdu = object(json!({
		"signatures": { "invitee.example": { "ed25519:policy_server": "policy" } },
	}));

	let added = json!({ "ed25519:policy_server": "answer", "ed25519:b": "invitee" });
	let merged = signed(pdu, added);
	let expected = json!({ "ed25519:policy_server": "policy", "ed25519:b": "invitee" });

	assert_eq!(merged["signatures"]["invitee.example"], expected);
}

#[test]
fn a_new_server_gets_the_added_set() {
	let pdu = object(json!({ "signatures": { "origin.example": { "ed25519:a": "origin" } } }));
	let merged = signed(pdu, json!({ "ed25519:b": "invitee" }));

	assert_eq!(merged["signatures"]["invitee.example"], json!({ "ed25519:b": "invitee" }));
	assert_eq!(merged["signatures"]["origin.example"], json!({ "ed25519:a": "origin" }));
}

pub(in crate::pdu) fn object(value: Value) -> CanonicalJsonObject {
	from_value(value).expect("canonical object")
}

fn signed(pdu: CanonicalJsonObject, added: Value) -> Value {
	let merged = with_server_signatures(pdu, server_name!("invitee.example"), object(added));

	to_value(merged).expect("serializable object")
}

#[test]
fn local_size_matches_federation_formatter() -> Result {
	for (version, kind) in [
		(RoomVersionId::V1, "m.room.message"),
		(RoomVersionId::V11, "m.room.message"),
		(RoomVersionId::V12, "m.room.create"),
	] {
		check_boundary(&version, kind)?;
	}

	Ok(())
}

fn check_boundary(version: &RoomVersionId, kind: &str) -> Result {
	let build = |pad| {
		let padded = |mut event: CanonicalJsonObject| {
			event.insert(
				"content".into(),
				CanonicalJsonObject::from([("pad".into(), "a".repeat(pad).into())]).into(),
			);

			event
		};

		let event = object(json!({
			"event_id": "$id:example.org", "room_id": "!room:example.org", "type": kind,
			"prev_events": ["$prev:example.org"], "auth_events": ["$auth:example.org"],
			"unsigned": {"transaction_id": "t"},
			"extension": "é\n\"", "hashes": {"sha256": "abc"},
			"signatures": {"example.org": {"ed25519:a": "sig"}}
		}));

		padded(event)
	};

	let size = |event| to_vec(&into_outgoing_federation(event, version)).map(|v| v.len());
	let empty = size(build(0))?;

	for len in [65_536_usize, 65_537] {
		let event = build(len.checked_sub(empty).unwrap());
		let result = check_local_size(&event, version);

		assert_eq!(size(event)?, len);
		if len == 65_536 {
			result?;
		} else {
			assert_eq!(result.unwrap_err().kind(), ErrorKind::TooLarge);
		}
	}

	Ok(())
}

/// The nesting check agrees with the parser that signing a transaction runs.
///
/// Its own limit falls at 124 containers of content, whichever containers they
/// are, and deep unsigned data does not count.
#[test]
fn nesting_matches_the_signing_parser() -> Result {
	for version in [RoomVersionId::V1, RoomVersionId::V11] {
		for levels in 123..=126 {
			check_nesting(&version, levels, objects(levels))?;
			check_nesting(&version, levels, arrays(levels))?;
		}
	}

	Ok(())
}

fn check_nesting(version: &RoomVersionId, levels: usize, content: CanonicalJsonValue) -> Result {
	let event = object(json!({
		"event_id": "$id:example.org", "room_id": "!room:example.org",
		"type": "m.test", "content": {}, "depth": 1,
		"prev_events": ["$prev:example.org"], "auth_events": ["$auth:example.org"],
		"signatures": {"example.org": {"ed25519:a": "sig"}},
	}));

	let event = with_field(event, "content", content);
	let unsigned = with_field(event.clone(), "unsigned", objects(200));
	let body = to_vec(&[[into_outgoing_federation(event.clone(), version)]])?;
	let signs = from_slice::<CanonicalJsonValue>(&body).is_ok();
	let refusal = check_local_nesting(&event)
		.err()
		.map(|error| error.kind());

	assert_eq!(signs, levels <= 124, "the parser's own limit at {levels}");
	assert_eq!(nests_to_sign(&event), signs, "{version} at {levels}");
	assert_eq!(nests_to_sign(&unsigned), signs, "unsigned data counted");
	assert_eq!(refusal, signs.is_false().then_some(ErrorKind::BadJson));

	Ok(())
}

/// A stored row reads back however deep its unsigned data nests.
///
/// Only the containers past the parser's limit become `null`; content is never
/// cut, and a row within the limit is borrowed.
#[test]
fn a_stored_row_reads_back() -> Result {
	let row = |unsigned: CanonicalJsonValue| {
		let row = object(json!({ "type": "m.test", "content": {}, "depth": 1 }));
		let unsigned =
			CanonicalJsonObject::from([("kept".into(), "beside".into()), ("n".into(), unsigned)]);

		with_field(with_field(row, "content", objects(126)), "unsigned", unsigned.into())
	};

	let null = || CanonicalJsonValue::Null;
	let cases = [
		(row(objects(125)), row(objects(125))),
		(row(arrays(125)), row(arrays(125))),
		(row(objects(126)), row(in_objects(null(), 125))),
		(row(arrays(127)), row(in_arrays(null(), 125))),
	];

	for (row, expected) in &cases {
		let stored = storable(row);
		let read: CanonicalJsonObject = from_slice(&to_vec(&stored)?)?;

		assert_eq!(&read, expected);
		assert_eq!(
			matches!(stored, Cow::Borrowed(_)),
			row == expected,
			"cut rows alone are copied"
		);
	}

	Ok(())
}

pub(in crate::pdu) fn objects(levels: usize) -> CanonicalJsonValue {
	in_objects(CanonicalJsonObject::new().into(), levels.saturating_sub(1))
}

fn in_objects(value: CanonicalJsonValue, levels: usize) -> CanonicalJsonValue {
	let wrapped = 0..levels;

	wrapped.fold(value, |inner, _| CanonicalJsonObject::from([("n".into(), inner)]).into())
}

fn arrays(levels: usize) -> CanonicalJsonValue {
	in_arrays(Vec::new().into(), levels.saturating_sub(1))
}

fn in_arrays(value: CanonicalJsonValue, levels: usize) -> CanonicalJsonValue {
	let wrapped = 0..levels;

	wrapped.fold(value, |inner, _| vec![inner].into())
}

fn with_field(
	mut event: CanonicalJsonObject,
	key: &str,
	value: CanonicalJsonValue,
) -> CanonicalJsonObject {
	event.insert(key.into(), value);
	event
}
