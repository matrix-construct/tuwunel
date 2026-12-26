mod appservice;
mod federation;
mod push;

use futures::{FutureExt, future::BoxFuture};
use tuwunel_core::{Error, Result, implement};

pub use self::federation::is_signable_edu;
use super::split::Split;
use crate::sending::{
	Destination, SendingEvent, Service,
	data::{Key, Keys, QueueItem},
};

pub(super) type SendingError = (Destination, Error);
pub(super) type SendingResult = Result<Destination, SendingError>;
pub(super) type SendingFuture<'a> = BoxFuture<'a, Completion>;

/// A finished transaction with the durable rows it carried.
///
/// Success acknowledges exactly these keys, leaving any other active row of
/// the destination in place. A transaction sending one room of a rejected
/// batch carries the split it advances. One whose rows all failed to load sent
/// nothing, which proves nothing about the peer, so it ends the split instead.
pub(super) struct Completion {
	pub(super) result: SendingResult,
	pub(super) keys: Keys,
	pub(super) split: Option<Split>,
}

#[implement(Service)]
pub(super) fn send_events(
	&self,
	dest: Destination,
	items: Vec<QueueItem>,
	split: Option<Split>,
) -> SendingFuture<'_> {
	debug_assert!(!items.is_empty(), "sending empty transaction");

	let (keys, events): (Keys, Vec<_>) = items.into_iter().unzip();

	match dest {
		| Destination::Push(user_id, pushkey) => self
			.send_events_dest_push(user_id, pushkey, events)
			.map(|result| Completion { result, keys, split })
			.boxed(), // heterogeneous SendingFutures
		| Destination::Federation(server) => async move {
			let (result, sent) = self
				.send_events_dest_federation(server, &keys, events)
				.await;

			Completion {
				result,
				keys,
				split: split.filter(|_| sent),
			}
		}
		.boxed(),
		| Destination::Appservice(id) => async move {
			let result = self
				.send_events_dest_appservice(id, &keys, events)
				.await;

			Completion { result, keys, split }
		}
		.boxed(),
	}
}

/// Returns the queue keys of a transaction's EDUs, in their order.
///
/// Two EDUs can hold the same bytes, as two typing notices do, but never the
/// same key, and a replay reads each back under its own. Hashed into the
/// transaction's ID, the keys tell a later EDU from a retried one.
fn edu_keys<'a>(keys: &'a [Key], events: &'a [SendingEvent]) -> impl Iterator<Item = &'a [u8]> {
	keys.iter()
		.zip(events)
		.filter(|(_, event)| matches!(event, SendingEvent::Edu(_)))
		.map(|(key, _)| key.as_slice())
}
