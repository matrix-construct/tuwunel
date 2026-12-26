use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use futures::StreamExt;
use ruma::{
	CanonicalJsonObject, CanonicalJsonValue, MilliSecondsSinceUnixEpoch, OwnedServerName,
	ServerName,
	api::federation::transactions::{edu::Edu, send_transaction_message::v1::Request},
	serde::Raw,
};
use serde_json::{Error as JsonError, Result as JsonResult, from_slice, from_str};
use tuwunel_core::{
	debug_warn, extract_variant, implement,
	utils::{
		IterStream, ReadyExt, budget, calculate_hash, future::TryExtExt, stream::WidebandExt,
	},
	warn,
};
use tuwunel_matrix::pdu::nests_to_sign;

use super::{SendingResult, edu_keys};
use crate::sending::{
	Destination, EduBuf, SendingEvent, Service, data::Key, sender::EDU_BYTES_LIMIT,
};

/// Send a federation transaction, reporting whether one went out at all.
///
/// Rows that all fail to load leave nothing to send; they still succeed, so
/// their keys are acknowledged. An EDU or event the transaction could not be
/// signed with is left out and acknowledged the same way, as are EDUs past
/// `EDU_BYTES_LIMIT`. Kept, it would fail this and every later transaction to
/// the server; a peer missing a left-out event asks for it once a later one
/// refers to it. A client's to-device message is refused before it is queued.
///
/// `keys` are the queue keys of `events`, in the same order. The transaction's
/// ID covers its body and the keys of its EDUs, so a replay of the same rows
/// repeats it and a later EDU with the same bytes does not.
#[implement(Service)]
#[tracing::instrument(
	name = "federation",
	level = "debug",
	skip(self, keys, events),
	fields(
		events = %events.len(),
	),
)]
pub(super) async fn send_events_dest_federation(
	&self,
	server: OwnedServerName,
	keys: &[Key],
	events: Vec<SendingEvent>,
) -> (SendingResult, bool) {
	let pdus: Vec<_> = events
		.iter()
		.filter_map(|event| extract_variant!(event, SendingEvent::Pdu))
		.stream()
		.wide_filter_map(|pdu_id| {
			self.services
				.timeline
				.get_pdu_json_from_id(pdu_id)
				.ok()
		})
		.wide_then(|pdu| {
			self.services
				.state_accessor
				.erased_for_server(&server, pdu)
		})
		.ready_filter(|pdu| sendable(&server, pdu))
		.wide_then(|pdu| {
			self.services
				.federation
				.format_pdu_into(pdu, None)
		})
		.collect()
		.await;

	let unsignable = |error: &JsonError| {
		debug_warn!(%server, %error, "Dropping an EDU that cannot be signed.");
	};

	let edus = events
		.iter()
		.filter_map(|event| extract_variant!(event, SendingEvent::Edu))
		.map(EduBuf::as_slice)
		.map(from_slice)
		.filter_map(Result::ok)
		.filter(|edu| signable(edu).inspect_err(unsignable).is_ok());

	let size = |edu: &Raw<Edu>| edu.json().get().len();
	let dropped = |edu: &Raw<Edu>| {
		debug_warn!(%server, len = size(edu), "Dropping an EDU past the transaction budget.");
	};

	let edus: Vec<_> = budget(edus, EDU_BYTES_LIMIT, size)
		.filter_map(|edu| edu.inspect_err(dropped).ok())
		.collect();

	if pdus.is_empty() && edus.is_empty() {
		return (Ok(Destination::Federation(server)), false);
	}

	let preimage = pdus
		.iter()
		.map(|raw| raw.get().as_bytes())
		.chain(edus.iter().map(|raw| raw.json().get().as_bytes()))
		.chain(edu_keys(keys, &events));

	let txn_hash = calculate_hash(preimage);
	let txn_id = &*URL_SAFE_NO_PAD.encode(txn_hash);
	let request = Request {
		transaction_id: txn_id.into(),
		origin: self.server.name.clone(),
		origin_server_ts: MilliSecondsSinceUnixEpoch::now(),
		pdus,
		edus,
	};

	let result = self
		.services
		.federation
		.execute_on(&self.services.client.sender, &server, request)
		.await;

	result
		.iter()
		.flat_map(|resp| resp.pdus.iter())
		.filter_map(|(event_id, result)| {
			result
				.as_ref()
				.err()
				.map(|error| (event_id, error))
		})
		.for_each(|(event_id, error)| {
			warn!(%txn_id, %server, %event_id, %error, "error sending PDU to remote server");
		});

	let result = match result {
		| Ok(_) => Ok(Destination::Federation(server)),
		| Err(error) => Err((Destination::Federation(server), error)),
	};

	(result, true)
}

/// Whether a transaction can be signed with this EDU in it.
///
/// An EDU that fails this is left out when its transaction is built. The test is
/// for a caller that can still tell the sender.
#[must_use]
pub fn is_signable_edu(serialized: &EduBuf) -> bool {
	from_slice(serialized)
		.and_then(|edu: Raw<Edu>| signable(&edu))
		.is_ok()
}

fn sendable(server: &ServerName, pdu: &CanonicalJsonObject) -> bool {
	if nests_to_sign(pdu) {
		return true;
	}

	let event_id = pdu
		.get("event_id")
		.and_then(CanonicalJsonValue::as_str);

	debug_warn!(%server, ?event_id, "Leaving out an event nested too deeply to sign.");

	false
}

/// Parses an EDU as signing the transaction parses it.
///
/// Signing refuses numbers canonical JSON lacks and bounds the nesting of the
/// whole body, in which an EDU sits two containers deep.
fn signable(edu: &Raw<Edu>) -> JsonResult<()> {
	let body: Raw<[[&Raw<Edu>; 1]; 1]> = Raw::new(&[[edu]])?;

	from_str::<[[CanonicalJsonValue; 1]; 1]>(body.json().get()).map(drop)
}
