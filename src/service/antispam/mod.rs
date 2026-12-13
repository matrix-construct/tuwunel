//! Asks HTTP antispam receivers whether to allow an action.
//!
//! Every receiver enabling the asked callback gets one request, in the order
//! of its ID, and the first refusal ends the walk: a deny always, a fault when
//! the receiver's `fail_open` for the callback is false. The walk returns what
//! refused, so each seat answers in its own way: a client error, a soft-fail
//! or a deferral.

mod body;
#[cfg_attr(
	not(test),
	expect(dead_code, reason = "the event check's seats call it")
)]
mod breaker;
mod metrics;
mod request;
#[cfg(test)]
mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use futures::{StreamExt, TryFutureExt, TryStreamExt};
use ruma::{EventId, RoomId, UserId, api::federation::membership::RawStrippedState};
use tuwunel_core::{
	Config, Error, Result,
	config::antispam::{Callback, Receiver, Receivers},
	debug_info, err, implement,
	utils::{BoolExt, IterStream},
	warn,
};
use tuwunel_matrix::PduEvent;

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

/// An invite a remote server sends to a local user.
///
/// The event ID is passed apart because the federation route's PDU carries a
/// placeholder until it is signed.
pub struct InboundInvite<'a> {
	/// The invite event as received.
	pub pdu: &'a PduEvent,

	/// The signed event's ID.
	pub event_id: &'a EventId,

	/// The local user invited.
	pub invitee: &'a UserId,

	/// The room's stripped state, as the remote server sent it.
	pub invite_room_state: &'a [RawStrippedState],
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

/// Asks the receivers whether a user may invite another into a room.
///
/// Asked for local inviters before any room lock is taken; an admin is not
/// asked about.
///
/// # Errors
///
/// A receiver's refusal, as the client's 403.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub async fn user_may_invite(
	&self,
	inviter: &UserId,
	invitee: &UserId,
	room_id: &RoomId,
) -> Result {
	let callback = Callback::UserMayInvite;

	if !self.asked_about(callback, inviter).await {
		return Ok(());
	}

	let question = Question {
		callback,
		body: Body::Invite { inviter, invitee, room_id },
		user: inviter,
		room_id: Some(room_id),
	};

	self.ask_current(&question).await
}

/// Asks the receivers whether a local user may join a room.
///
/// Asked before the join takes any lock, once per attempt; an admin is not
/// asked about. The invite is read only when a receiver will be asked.
///
/// # Errors
///
/// A receiver's refusal, as the client's 403.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub async fn user_may_join_room(&self, user: &UserId, room_id: &RoomId) -> Result {
	let callback = Callback::UserMayJoinRoom;

	if !self.asked_about(callback, user).await {
		return Ok(());
	}

	let is_invited = self
		.services
		.state_cache
		.is_invited(user, room_id)
		.await;

	let question = Question {
		callback,
		body: Body::Join { user, room: room_id, is_invited },
		user,
		room_id: Some(room_id),
	};

	self.ask_current(&question).await
}

/// Asks the receivers whether a remote server may invite a local user.
///
/// As Synapse does, `federated_user_may_invite` goes to every receiver
/// enabling it first, then `user_may_invite` to every receiver enabling that,
/// the second pass only when the first refused nothing. The remote inviter is
/// never exempt.
///
/// # Errors
///
/// A receiver's refusal, as the origin server's 403.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub async fn federated_user_may_invite(&self, invite: InboundInvite<'_>) -> Result {
	let InboundInvite {
		pdu,
		event_id,
		invitee,
		invite_room_state,
	} = invite;

	if !self.asks(&[Callback::FederatedUserMayInvite, Callback::UserMayInvite]) {
		return Ok(());
	}

	let (inviter, room_id) = (&pdu.sender, &pdu.room_id);
	let event = EventBody::invite(pdu, event_id, invite_room_state);
	let federated = Question {
		callback: Callback::FederatedUserMayInvite,
		body: Body::Event { event },
		user: inviter,
		room_id: Some(room_id),
	};

	let local = Question {
		callback: Callback::UserMayInvite,
		body: Body::Invite { inviter, invitee, room_id },
		..federated
	};

	let config = self.config();
	let receivers = &config.antispam;

	self.ask(receivers, &federated)
		.and_then(|()| self.ask(receivers, &local))
		.map_err(Into::into)
		.await
}

#[implement(Service)]
async fn asked_about(&self, callback: Callback, user: &UserId) -> bool {
	self.asks(&[callback]) && !self.services.admin.user_is_admin(user).await
}

/// Whether any receiver enables one of the callbacks.
///
/// Read from the live configuration and held across no await, so a server
/// without receivers pays one map check.
#[implement(Service)]
fn asks(&self, callbacks: &[Callback]) -> bool {
	self.services
		.config
		.antispam
		.values()
		.any(|receiver| {
			callbacks
				.iter()
				.any(|&callback| receiver.enables(callback))
		})
}

#[implement(Service)]
async fn ask_current(&self, question: &Question<'_>) -> Result {
	let config = self.config();

	self.ask(&config.antispam, question)
		.map_err(Into::into)
		.await
}

/// The configuration one ask reads throughout.
///
/// It is owned, so no reference into the reloadable configuration is held
/// across the walk's awaits.
#[implement(Service)]
#[inline]
fn config(&self) -> Arc<Config> { Arc::clone(&self.services.server.config) }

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
