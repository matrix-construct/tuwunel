//! Asks HTTP antispam receivers whether to allow an action.
//!
//! Every receiver enabling the asked callback gets one request, in the order
//! of its ID, and the first refusal ends the walk: a deny always, a fault when
//! the receiver's `fail_open` for the callback is false. The walk returns what
//! refused, so each seat answers in its own way: a client error, a soft-fail
//! or a deferral.

mod body;
mod breaker;
mod metrics;
mod request;
#[cfg(test)]
mod tests;

#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{net::IpAddr, sync::Arc, time::Duration};

use async_trait::async_trait;
use futures::{FutureExt, StreamExt, TryFutureExt, TryStreamExt};
use ruma::{
	DeviceId, EventId, RoomAliasId, RoomId, UserId,
	api::federation::membership::RawStrippedState,
	events::{TimelineEventType, room::member::MembershipState},
};
use tuwunel_core::{
	Config, Err, Error, Result,
	config::antispam::{Callback, Receiver, Receivers},
	debug, debug_info, err, implement,
	utils::{BoolExt, IterStream},
	warn,
};
use tuwunel_matrix::{Event, PduEvent, room::state::resolution::events::is_power_event};

pub use self::{
	body::{Body, EventBody},
	metrics::{Metrics, Verdicts},
};
use self::{
	breaker::Breaker,
	metrics::{Counters, Outcome},
	request::{Verdict, post},
};
use crate::{Args, SelfServices, service::make_name};

/// The text of a refusal when a receiver could not answer.
const UNAVAILABLE: &str = "The server's antispam service is unavailable.";

/// Asks the configured antispam receivers on behalf of the seats.
///
/// It holds only its verdict counters and the event check's backoff: each
/// ask reads the receivers the seat passes in, so a configuration reload
/// applies to the next ask.
pub struct Service {
	services: SelfServices,
	counters: Counters,
	breaker: Breaker,

	/// Event bodies built, so a test can show a disabled check builds none.
	#[cfg(test)]
	event_bodies: AtomicUsize,
}

/// The receivers to ask about events, read once one enables
/// `check_event_for_spam`.
///
/// Only [`Service::event_check`] makes one, so no event body is built and no
/// receiver is asked unless the callback is enabled.
pub struct EventCheck(Arc<Config>);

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

	/// The event, for logs, when the action is about one.
	pub event_id: Option<&'a EventId>,

	/// Whether a receiver that cannot answer admits the action whatever its
	/// `fail_open`, so the walk goes on to the next receiver.
	pub faults_admit: bool,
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

/// A login about to issue an access token.
///
/// The client's fields are those it sent, never the values the server fills
/// in, and a field it left out is `None`.
pub struct Login<'a> {
	/// The user logging in.
	pub user_id: &'a UserId,

	/// The device the client asked for.
	pub device_id: Option<&'a DeviceId>,

	/// The device's display name the client asked for.
	pub initial_display_name: Option<&'a str>,

	/// The client's `User-Agent`, when it sent a readable one.
	pub user_agent: Option<&'a str>,

	/// The client's address.
	pub ip: IpAddr,

	/// The single sign-on provider that authenticated the user, if any.
	pub auth_provider_id: Option<&'a str>,
}

/// How a local join stands with the `accept_make_join` veto.
///
/// The veto skips a user already joined, which holds only while the user
/// stays joined. The caller confirms membership under the room's lock through
/// [`Service::confirm_join`], because a leave in between would make the join
/// a new one no receiver allowed.
#[must_use]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Vetted {
	/// Nothing is left to confirm: the veto allowed the join, no receiver sets
	/// it, or the user is an admin.
	Settled,

	/// The veto was skipped because the user was joined.
	WhileJoined,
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
			breaker: Breaker::default(),
			#[cfg(test)]
			event_bodies: AtomicUsize::new(0),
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
	let body = || Body::Invite { inviter, invitee, room_id };

	self.ask_local(Callback::UserMayInvite, inviter, Some(room_id), body)
		.await
}

/// Asks the receivers whether a local user may join a room.
///
/// `user_may_join_room` is asked first, then, when a receiver sets
/// `check_all_joins`, the `accept_make_join` veto, so a join the first refuses
/// is not asked again. Both are asked before the join takes any lock, once per
/// attempt, and an admin is asked neither. The veto skips a user already
/// joined, which the caller confirms under its lock through [`Vetted`].
///
/// # Errors
///
/// A receiver's refusal, as the client's 403.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub async fn may_join(&self, user: &UserId, room_id: &RoomId) -> Result<Vetted> {
	if !self.asks(&[Callback::UserMayJoinRoom, Callback::AcceptMakeJoin])
		|| self.services.admin.user_is_admin(user).await
	{
		return Ok(Vetted::Settled);
	}

	self.user_may_join_room(user, room_id)
		.and_then(|()| self.accept_local_join(user, room_id))
		.await
}

#[implement(Service)]
async fn user_may_join_room(&self, user: &UserId, room_id: &RoomId) -> Result {
	let callback = Callback::UserMayJoinRoom;

	if !self.asks(&[callback]) {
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
		event_id: None,
		faults_admit: false,
	};

	self.ask_current(&question).await
}

/// Asks the `accept_make_join` veto about a local user's join.
///
/// A user already joined is not asked, so a change of display name or avatar,
/// a join over a join, is not refused while a receiver failing closed is down.
#[implement(Service)]
async fn accept_local_join(&self, user: &UserId, room_id: &RoomId) -> Result<Vetted> {
	if !self.asks(&[Callback::AcceptMakeJoin]) {
		return Ok(Vetted::Settled);
	}

	if self
		.services
		.state_cache
		.is_joined(user, room_id)
		.await
	{
		return Ok(Vetted::WhileJoined);
	}

	self.ask_current(&join_veto(user, room_id, None))
		.map_ok(|()| Vetted::Settled)
		.await
}

fn join_veto<'a>(
	user: &'a UserId,
	room_id: &'a RoomId,
	event_id: Option<&'a EventId>,
) -> Question<'a> {
	Question {
		callback: Callback::AcceptMakeJoin,
		body: Body::MakeJoin { user, room: room_id },
		user,
		room_id: Some(room_id),
		event_id,
		faults_admit: false,
	}
}

/// Asks the `accept_make_join` veto whether a remote server may prepare a join
/// for its user.
///
/// Asked about every `make_join` before the room is locked, when a receiver
/// sets `check_all_joins`; nothing is exempt.
///
/// # Errors
///
/// A deny, as the origin's 403. A receiver failing closed answers
/// `M_UNABLE_TO_AUTHORISE_JOIN`, on which the joining server tries another
/// server in the room.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub async fn accept_make_join(&self, user: &UserId, room_id: &RoomId) -> Result {
	if !self.asks(&[Callback::AcceptMakeJoin]) {
		return Ok(());
	}

	let config = self.config();

	self.ask(&config.antispam, &join_veto(user, room_id, None))
		.map_err(|refusal| match refusal.kind {
			| RefusalKind::Unavailable => err!(Request(UnableToAuthorizeJoin("{UNAVAILABLE}"))),
			| RefusalKind::Denied(_) => refusal.into(),
		})
		.await
}

/// Asks the `accept_make_join` veto about a joining server's own join, sent
/// to complete the join through this server.
///
/// The joining server awaits the answer, so a receiver failing closed refuses
/// the join as a deny does; that server may try again, or join through another
/// server in the room.
///
/// # Errors
///
/// A deny, or a fault of a receiver failing closed, for the caller to
/// soft-fail the join.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub async fn accept_sent_join(&self, pdu: &PduEvent) -> Result<(), Refusal> {
	self.accept_received_join(pdu, false).await
}

/// Asks the `accept_make_join` veto about a remote user's own join a peer
/// pushed.
///
/// A receiver that cannot answer admits the join, whatever its `fail_open`,
/// and the next is asked: the peer that pushed the join hears of no refusal
/// that would prompt it to offer the join again, so a fault that refused it
/// would hide it for good.
///
/// # Errors
///
/// A deny, for the caller to soft-fail the join.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub async fn accept_pushed_join(&self, pdu: &PduEvent) -> Result<(), Refusal> {
	self.accept_received_join(pdu, true).await
}

/// Asks the veto about an `m.room.member` join whose sender is its state key
/// and not a local user, when a receiver sets `check_all_joins`; nothing is
/// exempt.
#[implement(Service)]
async fn accept_received_join(&self, pdu: &PduEvent, faults_admit: bool) -> Result<(), Refusal> {
	let user = pdu.sender();

	if !self.asks(&[Callback::AcceptMakeJoin])
		|| self
			.services
			.server
			.is_ours(user.server_name().as_str())
		|| pdu.membership_for(user) != Some(MembershipState::Join)
	{
		return Ok(());
	}

	let config = self.config();
	let question = Question {
		faults_admit,
		..join_veto(user, &pdu.room_id, Some(&pdu.event_id))
	};

	self.ask(&config.antispam, &question)
		.boxed() // size firewall
		.await
}

/// Confirms, under the caller's room lock, that a join the veto skipped is
/// still a join over a join.
///
/// Membership is read again only for a skip, under the lock the caller holds,
/// so no leave can come between the read and the join's write.
///
/// # Errors
///
/// The user is no longer joined: the join is refused, and the client's next
/// attempt is asked the veto, the user being out of the room.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub async fn confirm_join(&self, vetted: Vetted, user: &UserId, room_id: &RoomId) -> Result {
	if vetted == Vetted::Settled
		|| self
			.services
			.state_cache
			.is_joined(user, room_id)
			.await
	{
		return Ok(());
	}

	Err!(Request(Unknown("The membership changed during the join; try again.")))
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
		event_id: Some(event_id),
		faults_admit: false,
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

/// Asks the receivers whether a local user may create or upgrade a room.
///
/// Asked before the room takes a count or any lock; an admin is not asked
/// about.
///
/// # Errors
///
/// A receiver denying it, or failing to answer while the callback fails
/// closed; the route answers either with a 403.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub async fn user_may_create_room(&self, user_id: &UserId) -> Result {
	self.ask_local(Callback::UserMayCreateRoom, user_id, None, || Body::CreateRoom { user_id })
		.await
}

/// Asks the receivers whether a local user may create a room alias.
///
/// Asked before the alias is stored; an admin is not asked about.
///
/// # Errors
///
/// A receiver denying it, or failing to answer while the callback fails
/// closed; the route answers either with a 403.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub async fn user_may_create_room_alias(&self, user_id: &UserId, alias: &RoomAliasId) -> Result {
	let body = || Body::CreateRoomAlias { user_id, room_alias: alias };

	self.ask_local(Callback::UserMayCreateRoomAlias, user_id, None, body)
		.await
}

/// Asks the receivers whether a local user may publish a room in the
/// directory.
///
/// Asked only to publish, never to unpublish; an admin is not asked about.
///
/// # Errors
///
/// A receiver denying it, or failing to answer while the callback fails
/// closed. The visibility route answers either with a 403; createRoom creates
/// the room unlisted.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub async fn user_may_publish_room(&self, user_id: &UserId, room_id: &RoomId) -> Result {
	let body = || Body::PublishRoom { user_id, room_id };

	self.ask_local(Callback::UserMayPublishRoom, user_id, Some(room_id), body)
		.await
}

/// Asks the receivers whether a login may issue an access token.
///
/// Asked once the account may log in, before any token or device is written;
/// an admin is not asked about. `usable` checks the account again once the
/// receivers allow the login, since it may have been deactivated or locked
/// while they answered; it is awaited only when a receiver was asked.
///
/// # Errors
///
/// A receiver denying it, or failing to answer while the callback fails
/// closed; `/login` answers either with a 403, the token endpoint with
/// `invalid_grant`. Otherwise `usable`'s error.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub async fn check_login_for_spam<Usable>(
	&self,
	Login {
		user_id,
		device_id,
		initial_display_name,
		user_agent,
		ip,
		auth_provider_id,
	}: Login<'_>,
	usable: Usable,
) -> Result
where
	Usable: Future<Output = Result> + Send,
{
	let callback = Callback::CheckLoginForSpam;

	if !self.asked_about(callback, user_id).await {
		return Ok(());
	}

	let body = Body::Login {
		user_id,
		device_id,
		initial_display_name,
		request_info: [(user_agent, ip)],
		auth_provider_id,
	};

	let question = Question {
		callback,
		body,
		user: user_id,
		room_id: None,
		event_id: None,
		faults_admit: false,
	};

	self.ask_current(&question).await?;
	usable.await
}

/// Keeps the event check for a local sender, unless the sender is an admin.
///
/// Admins are never asked about, so the admin room's commands keep working
/// while a receiver failing closed is down.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub async fn sender_check(&self, check: EventCheck, sender: &UserId) -> Option<EventCheck> {
	self.services
		.admin
		.user_is_admin(sender)
		.await
		.is_false()
		.then_some(check)
}

/// The receivers to ask about events, when one enables
/// `check_event_for_spam`.
///
/// Reads the live configuration once and keeps that snapshot only if a
/// receiver enables the callback. Otherwise the check needs no allocation,
/// lock or await.
#[implement(Service)]
#[must_use]
pub fn event_check(&self) -> Option<EventCheck> {
	let config: &Arc<Config> = &self.services.server.config;

	enabled(&config.antispam, &[Callback::CheckEventForSpam])
		.then(|| EventCheck(Arc::clone(config)))
}

fn enabled(receivers: &Receivers, callbacks: &[Callback]) -> bool {
	receivers.values().any(|receiver| {
		callbacks
			.iter()
			.any(|&callback| receiver.enables(callback))
	})
}

/// Asks the receivers about an event a local user sends.
///
/// A redaction or a power event is never asked about.
///
/// # Errors
///
/// A receiver's refusal: a deny is the client's 403, and a receiver that
/// could not answer, its callback failing closed, a 503 the client may retry.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub async fn check_sent_event(&self, check: &EventCheck, pdu: &PduEvent) -> Result {
	if unasked(pdu) {
		return Ok(());
	}

	self.ask_about_event(check, pdu)
		.map_err(Into::into)
		.await
}

/// Whether an event is never asked about: a redaction or a power event.
///
/// A refusal of either would leave a redaction, a ban, a kick or a change of
/// power unapplied, on this server alone when the event was received.
fn unasked(pdu: &PduEvent) -> bool {
	*pdu.kind() == TimelineEventType::RoomRedaction || is_power_event(pdu)
}

/// Asks the receivers about an event received from another server.
///
/// Never about a redaction, a power event, or an event of a local sender,
/// which is asked about when it is sent.
///
/// # Errors
///
/// A receiver's refusal, for the caller to soft-fail or defer the event.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub async fn check_received_event(
	&self,
	check: &EventCheck,
	pdu: &PduEvent,
) -> Result<(), Refusal> {
	let local = self
		.services
		.server
		.is_ours(pdu.sender().server_name().as_str());

	if local || unasked(pdu) {
		return Ok(());
	}

	self.ask_about_event(check, pdu).await
}

/// Asks every receiver enabling `check_event_for_spam` about the event, each
/// through its backoff.
#[implement(Service)]
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		event_id = %pdu.event_id,
	),
)]
async fn ask_about_event(&self, check: &EventCheck, pdu: &PduEvent) -> Result<(), Refusal> {
	#[cfg(test)]
	self.event_bodies.fetch_add(1, Ordering::Relaxed);

	let question = Question {
		callback: Callback::CheckEventForSpam,
		body: Body::Event { event: EventBody::new(pdu) },
		user: &pdu.sender,
		room_id: Some(&pdu.room_id),
		event_id: Some(&pdu.event_id),
		faults_admit: false,
	};

	let client = &self.services.client.antispam;

	walk(&check.0.antispam, &question, &self.counters, |id, receiver| {
		let timeout = Duration::from_secs(receiver.timeout);

		self.breaker
			.ask(id, timeout, || post(client, receiver, question.callback, &question.body))
	})
	.await
}

#[implement(Service)]
async fn ask_local<'a, Make>(
	&self,
	callback: Callback,
	user: &'a UserId,
	room_id: Option<&'a RoomId>,
	body: Make,
) -> Result
where
	Make: FnOnce() -> Body<'a>,
{
	if !self.asked_about(callback, user).await {
		return Ok(());
	}

	let question = Question {
		callback,
		body: body(),
		user,
		room_id,
		event_id: None,
		faults_admit: false,
	};

	self.ask_current(&question).await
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
	enabled(&self.services.config.antispam, callbacks)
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

	walk(receivers, question, &self.counters, |_, receiver| {
		post(client, receiver, question.callback, &question.body)
	})
	.await
}

/// Walks the receivers enabling the question's callback, sending each request
/// through `ask` with the receiver's ID.
///
/// Each receiver asked is counted under the question's callback.
async fn walk<'a, Ask, Asked>(
	receivers: &'a Receivers,
	question: &Question<'_>,
	counters: &Counters,
	ask: Ask,
) -> Result<(), Refusal>
where
	Ask: Fn(&'a str, &'a Receiver) -> Asked + Sync,
	Asked: Future<Output = Verdict> + Send,
{
	receivers
		.iter()
		.filter(|(_, receiver)| receiver.enables(question.callback))
		.stream()
		.map(Ok)
		.try_for_each(async |(id, receiver)| {
			settle(id, receiver, question, counters, ask(id, receiver).await)
		})
		.await
}

/// Counts the verdict, passes an allow, logs a deny or a fault, and refuses
/// unless the fault fails open.
///
/// A fault is counted as admitted or refused by the same `fail_open` that
/// decides whether the walk goes on. A receiver skipped while it backs off
/// settles as a fault, logged only at debug level, so a receiver that stopped
/// answering warns once per backoff window.
fn settle(
	id: &str,
	receiver: &Receiver,
	question: &Question<'_>,
	counters: &Counters,
	verdict: Verdict,
) -> Result<(), Refusal> {
	let &Question {
		callback,
		user,
		room_id,
		event_id,
		faults_admit,
		..
	} = question;

	let opens = || faults_admit || receiver.fails_open(callback);
	let (room_id, event_id) = (room_id.map(RoomId::as_str), event_id.map(EventId::as_str));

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
				event_id,
				text = text.as_deref(),
				"Antispam receiver refused"
			);

			Err(Refusal {
				callback,
				kind: RefusalKind::Denied(text),
			})
		},
		| Verdict::Fault(error) => {
			let open = opens();

			warn!(
				receiver = id,
				callback = callback.as_str(),
				%user,
				room_id,
				event_id,
				open,
				%error,
				"Antispam receiver did not answer"
			);

			faulted(open, callback, counters)
		},
		| Verdict::Skipped => {
			let open = opens();

			debug!(
				receiver = id,
				callback = callback.as_str(),
				%user,
				room_id,
				event_id,
				open,
				"Antispam receiver skipped while it backs off"
			);

			faulted(open, callback, counters)
		},
	}
}

fn faulted(open: bool, callback: Callback, counters: &Counters) -> Result<(), Refusal> {
	counters.count(callback, open.copy_or(Outcome::FaultClosed, Outcome::FaultOpen));

	BoolExt::ok_or(open, Refusal { callback, kind: RefusalKind::Unavailable })
}

/// Converts a refusal into the error a client sees.
///
/// A deny is 403 `M_FORBIDDEN` with the receiver's text, else the callback's.
/// A receiver that could not answer, its callback failing closed, is 403
/// `M_UNKNOWN`, except for a local user's event: no remote server is ever
/// answered there, so it is a 503 the client retries.
impl From<Refusal> for Error {
	fn from(Refusal { callback, kind }: Refusal) -> Self {
		match kind {
			| RefusalKind::Unavailable if callback == Callback::CheckEventForSpam =>
				err!(RequestStatus(SERVICE_UNAVAILABLE, Unknown("{UNAVAILABLE}"))),
			| RefusalKind::Unavailable =>
				err!(RequestStatus(FORBIDDEN, Unknown("{UNAVAILABLE}"))),
			| RefusalKind::Denied(text) => {
				let text = text
					.as_deref()
					.unwrap_or_else(|| callback.refusal());

				err!(Request(Forbidden("{text}")))
			},
		}
	}
}
