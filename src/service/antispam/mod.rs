//! Asks HTTP antispam receivers whether to allow an action.
//!
//! Every receiver enabling the asked callback gets one request, in the order
//! of its ID, and the first refusal ends the walk: a deny always, a fault when
//! the receiver's `fail_open` for the callback is false. The walk returns what
//! refused, so each seat answers in its own way: a client error, a soft-fail
//! or a deferral.

mod body;
mod metrics;
mod request;
#[cfg(test)]
mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use futures::{StreamExt, TryStreamExt};
use ruma::{RoomId, UserId};
use tuwunel_core::{
	Error, Result,
	config::antispam::{Callback, Receiver, Receivers},
	debug_info, err, implement,
	utils::{BoolExt, IterStream},
	warn,
};

pub use self::{
	body::{Body, EventBody},
	metrics::{Metrics, Verdicts},
};
use self::{
	metrics::{Counters, Outcome},
	request::{Verdict, post},
};
use crate::{Args, SelfServices, service::make_name};

/// Asks the configured antispam receivers on behalf of the seats.
///
/// It holds only its verdict counters: each ask reads the receivers the seat
/// passes in, so a configuration reload applies to the next ask.
pub struct Service {
	services: SelfServices,
	counters: Counters,
}

/// One seat's question for the receivers.
///
/// Only receivers enabling the callback are asked, each with the same body.
pub struct Question<'a> {
	/// The callback asked, which picks the receivers.
	pub callback: Callback,

	/// The callback's body.
	pub body: Body<'a>,

	/// The acting user, for logs.
	pub user: &'a UserId,

	/// The room, for logs, when the action has one.
	pub room_id: Option<&'a RoomId>,
}

/// A receiver's refusal of an action.
///
/// Each seat turns it into its own answer; a client seat converts it into an
/// [`Error`].
#[derive(Debug)]
pub struct Refusal {
	/// The callback refused.
	pub callback: Callback,

	/// Whether the receiver denied it or could not answer.
	pub kind: RefusalKind,
}

/// Why an action was refused.
///
/// A deny carries the receiver's verdict, an unavailable receiver none, so a
/// seat can answer the two differently.
#[derive(Debug)]
pub enum RefusalKind {
	/// The receiver denied it, with its own text when it gave one.
	Denied(Option<String>),

	/// The receiver could not answer, and its callback fails closed.
	Unavailable,
}

#[async_trait]
impl crate::Service for Service {
	fn build(args: &Args<'_>) -> Result<Arc<Self>> {
		Ok(Arc::new(Self {
			services: args.services.clone(),
			counters: Counters::default(),
		}))
	}

	fn name(&self) -> &str { make_name(module_path!()) }
}

/// Asks every receiver enabling the question's callback, in ID order, until
/// one refuses.
///
/// With no receiver enabling the callback nothing is sent and the action is
/// allowed. A receiver that cannot answer is passed over when its callback
/// fails open, and the walk goes on to the next.
///
/// # Errors
///
/// The first deny, or the first fault of a receiver whose callback fails
/// closed.
#[implement(Service)]
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(callback = question.callback.as_str())
)]
pub async fn ask(&self, receivers: &Receivers, question: &Question<'_>) -> Result<(), Refusal> {
	let client = &self.services.client.antispam;

	walk(receivers, question, &self.counters, |receiver| {
		post(client, receiver, question.callback, &question.body)
	})
	.await
}

/// The walk over the receivers, with the request to each passed in.
///
/// Each receiver asked is counted under the question's callback.
async fn walk<'a, Ask, Asked>(
	receivers: &'a Receivers,
	question: &Question<'_>,
	counters: &Counters,
	ask: Ask,
) -> Result<(), Refusal>
where
	Ask: Fn(&'a Receiver) -> Asked + Sync,
	Asked: Future<Output = Verdict> + Send,
{
	receivers
		.iter()
		.filter(|(_, receiver)| receiver.enables(question.callback))
		.stream()
		.map(Ok)
		.try_for_each(async |(id, receiver)| {
			settle(id, receiver, question, counters, ask(receiver).await)
		})
		.await
}

/// Counts the verdict, passes an allow, logs a deny or a fault, and refuses
/// unless the fault fails open.
///
/// A fault is counted as admitted or refused by the same `fail_open` that
/// decides whether the walk goes on.
fn settle(
	id: &str,
	receiver: &Receiver,
	question: &Question<'_>,
	counters: &Counters,
	verdict: Verdict,
) -> Result<(), Refusal> {
	let &Question { callback, user, room_id, .. } = question;
	let room_id = room_id.map(RoomId::as_str);

	match verdict {
		| Verdict::Allow => {
			counters.count(callback, Outcome::Allowed);

			Ok(())
		},
		| Verdict::Deny(text) => {
			counters.count(callback, Outcome::Denied);
			debug_info!(
				receiver = id,
				callback = callback.as_str(),
				%user,
				room_id,
				text = text.as_deref(),
				"Antispam receiver refused"
			);

			Err(Refusal {
				callback,
				kind: RefusalKind::Denied(text),
			})
		},
		| Verdict::Fault(error) => {
			let open = receiver.fails_open(callback);

			counters.count(callback, open.copy_or(Outcome::FaultClosed, Outcome::FaultOpen));
			warn!(
				receiver = id,
				callback = callback.as_str(),
				%user,
				room_id,
				open,
				%error,
				"Antispam receiver did not answer"
			);

			BoolExt::ok_or(open, Refusal { callback, kind: RefusalKind::Unavailable })
		},
	}
}

/// Converts a refusal into the error a client sees.
///
/// A deny is 403 `M_FORBIDDEN` with the receiver's text, else the callback's.
/// A receiver that could not answer, its callback failing closed, is 403
/// `M_UNKNOWN`, never a 5xx.
impl From<Refusal> for Error {
	fn from(Refusal { callback, kind }: Refusal) -> Self {
		match kind {
			| RefusalKind::Unavailable => err!(RequestStatus(
				FORBIDDEN,
				Unknown("The server's antispam service is unavailable.")
			)),
			| RefusalKind::Denied(text) => {
				let text = text
					.as_deref()
					.unwrap_or_else(|| callback.refusal());

				err!(Request(Forbidden("{text}")))
			},
		}
	}
}
