use std::sync::atomic::Ordering;

use futures::future::ready;
use serde_json::{Value, from_slice};
use tuwunel_core::{
	Err, Result, implement,
	ruma::{RoomId, UserId},
};
use tuwunel_service::Services;

use super::{DELIVERY_TIMEOUT, Peer, client::poll_until};

/// A transaction as a peer received it.
///
/// Two are equal when the second repeats the first under the same ID.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Transaction {
	id: String,
	events: usize,
	edus: Vec<Value>,
}

#[derive(Clone, Copy, Debug)]
enum Typing {
	Start,
	Stop,
}

const NEVER: u64 = u64::MAX;

/// Two typing stops with the same bytes reach the peer under different
/// transaction IDs.
///
/// A peer that remembers the IDs it has handled drops a repeated one. Each stop
/// travels alone, so nothing else in its transaction tells the two apart.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn a_repeated_typing_notice_gets_its_own_transaction(
	services: &Services,
	peer: &Peer,
	user_id: &UserId,
	room_id: &RoomId,
) -> Result {
	for times in 1..=2 {
		services
			.typing
			.typing_add(user_id, room_id, NEVER)
			.await?;

		peer.notified(Typing::Start, times).await?;
		services
			.typing
			.typing_remove(user_id, room_id)
			.await?;

		peer.notified(Typing::Stop, times).await?;
	}

	let stops = peer.typing_notices(Typing::Stop);
	let [first, second] = stops.as_slice() else {
		return Err!("the peer got other than two typing stops: {stops:?}");
	};

	assert_eq!((first.events, first.edus.len()), (0, 1), "the first stop travels alone");
	assert_eq!((second.events, &second.edus), (0, &first.edus), "the second repeats it");
	assert_ne!(first.id, second.id, "the second stop repeats the first one's ID");

	Ok(())
}

/// A transaction the peer refuses is sent again under the same ID.
///
/// It carries one typing notice. Clearing the peer's failure retries it without
/// waiting out the backoff.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn a_refused_transaction_is_retried_under_its_id(
	services: &Services,
	peer: &Peer,
	user_id: &UserId,
	room_id: &RoomId,
) -> Result {
	let sent = peer.typing_notices(Typing::Start).len();

	peer.refuse.store(true, Ordering::Release);
	services
		.typing
		.typing_add(user_id, room_id, NEVER)
		.await?;

	let retried = async || {
		services.sending.reset_peer(&peer.name).await;
		peer.typing_notices(Typing::Start)
			.len()
			.gt(&sent.saturating_add(1))
	};

	assert!(
		poll_until(DELIVERY_TIMEOUT, retried).await,
		"the refused notice was not retried"
	);

	let starts = peer.typing_notices(Typing::Start);
	let [refused, retried, ..] = &starts[sent..] else {
		return Err!("the peer got fewer than two attempts: {starts:?}");
	};

	assert_eq!((refused.events, refused.edus.len()), (0, 1), "the notice travels alone");
	assert_eq!(refused, retried, "the retry differs from the refused transaction");

	Ok(())
}

impl Transaction {
	/// Reads a transaction from its ID and body.
	///
	/// A body that does not parse carries nothing.
	pub(crate) fn new(id: String, body: &[u8]) -> Self {
		let body: Value = from_slice(body).unwrap_or_default();
		let listed = |name: &str| body[name].as_array().cloned().unwrap_or_default();

		Self {
			id,
			events: listed("pdus").len(),
			edus: listed("edus"),
		}
	}
}

#[implement(Peer)]
#[tracing::instrument(level = "debug", skip_all)]
async fn notified(&self, typing: Typing, times: usize) -> Result {
	let notified = || ready(self.typing_notices(typing).len().ge(&times));

	if !poll_until(DELIVERY_TIMEOUT, notified).await {
		return Err!("fewer than {times} typing notices of {typing:?} reached {}", self.name);
	}

	Ok(())
}

/// Returns the transactions carrying a typing notice of one kind.
///
/// They come in the order the peer received them, refused ones included.
#[implement(Peer)]
fn typing_notices(&self, typing: Typing) -> Vec<Transaction> {
	let started = matches!(typing, Typing::Start);
	let notice =
		|edu: &Value| edu["edu_type"] == "m.typing" && edu["content"]["typing"] == started;

	self.transactions
		.lock()
		.expect("received transactions")
		.iter()
		.filter(|transaction| transaction.edus.iter().any(notice))
		.cloned()
		.collect()
}
