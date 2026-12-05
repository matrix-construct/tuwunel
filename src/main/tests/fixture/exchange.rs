//! What passes between the server under test and the federation peers a test
//! plays: transactions either way, and a peer's answer to an invite.
//!
//! Only a binary declaring it by path compiles it, so the boot fixture's other
//! binaries stay free of its dead code. A binary declaring it also declares
//! `server_keys`.

use axum::{Json, http::StatusCode};
use serde_json::{Value, from_slice, json, value::RawValue as RawJsonValue};
use tuwunel_core::ruma::{
	CanonicalJsonObject, MilliSecondsSinceUnixEpoch, OwnedEventId, OwnedServerName,
	RoomVersionId, ServerName, TransactionId,
	api::federation::transactions::send_transaction_message::v1::Request as TransactionRequest,
	exports::serde::Deserialize, signatures::Ed25519KeyPair,
};
use tuwunel_matrix::event::gen_event_id;

use super::server_keys::countersigned_invite;

/// An event a transaction to a peer carried, with the ID the peer derives.
pub(crate) type Carried = (OwnedEventId, CanonicalJsonObject);

/// The events a transaction to a peer carries; its EDUs are not read.
#[derive(Default, Deserialize)]
#[serde(crate = "tuwunel_core::ruma::exports::serde")]
struct Pdus {
	#[serde(default)]
	pdus: Vec<CanonicalJsonObject>,
}

pub(crate) fn transaction(origin: OwnedServerName, pdu: Box<RawJsonValue>) -> TransactionRequest {
	let now = MilliSecondsSinceUnixEpoch::now();
	let mut request = TransactionRequest::new(TransactionId::new(), origin, now); // non_exhaustive

	request.pdus = vec![pdu];
	request
}

/// The events a transaction's body carries, each with the ID a peer derives
/// under `room_version`.
///
/// A body that does not parse carries none, and an event whose ID cannot be
/// derived is passed over.
pub(crate) fn carried<'a>(
	body: &[u8],
	room_version: &'a RoomVersionId,
) -> impl Iterator<Item = Carried> + 'a {
	let Pdus { pdus } = from_slice(body).unwrap_or_default();

	pdus.into_iter().filter_map(move |pdu| {
		gen_event_id(&pdu, room_version)
			.ok()
			.map(|event_id| (event_id, pdu))
	})
}

/// Answers a transaction, or any other federation request, as accepted.
///
/// A failed delivery would put the peer in backoff, holding later ones back.
pub(crate) async fn accept() -> Json<Value> { Json(json!({ "pdus": {} })) }

/// A peer's answer to an invite to one of its users: the event countersigned
/// under each of `keys`, as the peer's server accepts it.
///
/// An invite it cannot sign is answered with a server error naming why.
pub(crate) fn invite_answer(
	body: &[u8],
	name: &ServerName,
	keys: &[&Ed25519KeyPair],
) -> (StatusCode, Json<Value>) {
	let invite: Value = from_slice(body).unwrap_or_default();

	match countersigned_invite(&invite, name, keys) {
		| Ok(event) => (StatusCode::OK, Json(json!({ "event": event }))),
		| Err(error) =>
			(StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": error.to_string() }))),
	}
}
