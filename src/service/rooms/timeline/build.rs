//! Builds and appends locally authored room events.
//!
//! Event construction, authorization, signing, state advancement, and timeline
//! insertion are coordinated under the caller's room state guard. Each event's
//! write holds the federation record that hands it to the room's servers.

use std::{borrow::Borrow, iter::once, time::Duration};

use futures::{FutureExt, TryFutureExt, TryStreamExt, future::try_join};
use ruma::{
	CanonicalJsonObject, CanonicalJsonValue, EventId, MilliSecondsSinceUnixEpoch, OwnedEventId,
	RoomId, UserId,
	events::{
		TimelineEventType,
		room::member::{MembershipState, RoomMemberEventContent},
	},
	room_id,
	serde::Raw,
};
use tuwunel_core::{
	Err, Result, boxed, err, implement,
	utils::{BoolExt, IterStream, OptionExt, random_string, result::NotFound, time::now},
};
use tuwunel_database::Txn;
use tuwunel_matrix::{
	StateKey,
	event::Event,
	pdu::{PduBuilder, PduEvent, RawPduId},
};

use super::{
	RoomMutexGuard, SendGuard,
	append::{Append, Install},
	redact::Arrival,
};
use crate::{
	antispam::EventCheck,
	rooms::obligations::Audience,
	transaction_ids::{ClientTxn, RoomScope, RoomTxn},
};

const NONCE_KEY: &str = "uwu.woof";

const NONCE_LENGTH: usize = 8;

// A create sets the room's old-event cutoff, so one dated ahead drops gapped federated events.
const CREATE_TIMESTAMP_SKEW: Duration = Duration::from_mins(1);

/// What a hashed-ID create does when its room ID is already taken.
///
/// The choice follows who fixed the inputs the hash is taken over: a room ID
/// the client predicted is refused, one the server chose is rehashed.
#[derive(Clone, Copy, Debug)]
pub enum Collision<'a> {
	/// The server chose the inputs, so the event is rehashed once with a nonce
	/// key in its content, which MSC4291 allows.
	Retry,

	/// A client fixed the inputs to predict the room ID, so the create is
	/// refused, as is a hash that misses the ID the client expects.
	Refuse(Option<&'a str>),
}

struct CreateInputs<'a> {
	sender: &'a UserId,
	timestamp: Option<MilliSecondsSinceUnixEpoch>,
}

/// An event checked and signed for storing.
///
/// `redacts` is the redaction target the check resolved, so the store locks
/// the target its authorization was decided on.
struct Signed<'a> {
	pdu: &'a PduEvent,
	json: CanonicalJsonObject,
	redacts: Option<&'a EventId>,
	client_txn: Option<ClientTxn<'a>>,

	/// The pending redactions the event met, when its room was unlocked while it
	/// was signed.
	///
	/// An event signed under the guard has none: a redaction of it waits for the
	/// guard and finds it placed.
	arrival: Option<&'a Arrival>,
}

/// Names who builds a local event, where, under which guard, which client
/// transaction it answers, and whether the antispam receivers are asked.
///
/// The state guard is the stored room's, held through the store; an ordinary
/// event is built under it too, a hashed create under the placeholder room's.
/// The transaction, if any, is answered with the stored event's ID.
#[derive(Clone, Copy)]
pub struct Local<'a> {
	/// The event's sender.
	pub sender: &'a UserId,

	/// The room the event is built in.
	pub room_id: &'a RoomId,

	/// When present, the stored event's ID is recorded as this transaction's
	/// response.
	pub client_txn: Option<ClientTxn<'a>>,

	/// The room's state guard.
	pub state_lock: &'a RoomMutexGuard,

	/// Whether the antispam receivers are asked about the event before it is
	/// stored, which only a client's request sets. Membership, redactions,
	/// power events and an admin's events are not asked about even then.
	pub ask_antispam: bool,
}

/// A client's message event, with the transaction its stored ID answers.
///
/// The caller decides `admin_channel` and confirms it under the state guard it
/// passes along with the message, so the room's eligibility holds for the send.
pub struct Message<'a> {
	/// The event to build.
	pub pdu_builder: PduBuilder,

	/// The client transaction the stored event's ID is recorded for.
	pub txn: RoomTxn<'a>,

	/// The scope the transaction's response is recorded under.
	pub scope: RoomScope<'a>,

	/// Whether the caller admitted a suspended sender's message as one to the
	/// server's admins (MSC3823), which keeps the room held throughout.
	pub admin_channel: bool,
}

/// Builds and persists a list of locally authored room events, each as
/// `build_and_append_pdu` does, in the order given.
///
/// The first failure ends the list and is returned; the events before it stay.
#[implement(super::Service)]
#[tracing::instrument(level = "trace", skip_all)]
pub async fn build_and_append_pdus<Pdus>(
	&self,
	pdus: Pdus,
	sender: &UserId,
	room_id: &RoomId,
	state_lock: &RoomMutexGuard,
) -> Result
where
	Pdus: IntoIterator<Item = PduBuilder, IntoIter: Send> + Send,
{
	pdus.into_iter()
		.try_stream()
		.try_for_each(|pdu| {
			self.build_and_append_pdu(pdu, sender, room_id, state_lock)
				.map_ok(|_| ())
		})
		.boxed() // size firewall
		.await
}

/// Builds, signs, validates, and persists a locally authored room event.
///
/// The caller's state guard serializes state derivation and advancement while
/// the event is inserted into the accepted timeline. A timeline effect's
/// failure can be returned after the event and room state are stored. The
/// event's federation record commits with it, or in a write of its own when
/// another path placed the event first, and delivery to the room's servers
/// runs later from that record.
#[implement(super::Service)]
pub fn build_and_append_pdu<'a>(
	&'a self,
	pdu_builder: PduBuilder,
	sender: &'a UserId,
	room_id: &'a RoomId,
	state_lock: &'a RoomMutexGuard,
) -> impl Future<Output = Result<OwnedEventId>> + Send + 'a {
	let local = Local {
		sender,
		room_id,
		client_txn: None,
		state_lock,
		ask_antispam: false,
	};

	self.build_and_append_pdu_with(pdu_builder, local)
}

/// Builds and persists a locally authored room event as `build_and_append_pdu`
/// does, answering the request's client transaction, if any, with its ID.
///
/// An event this call stores carries the answer in its own write, so a retry
/// finds the event whenever it exists, including when this returns an error
/// from work done after storage. If another path already stored the event in
/// the live timeline, the transaction records that event's ID.
#[implement(super::Service)]
pub fn build_and_append_pdu_with<'a>(
	&'a self,
	pdu_builder: PduBuilder,
	local: Local<'a>,
) -> impl Future<Output = Result<OwnedEventId>> + Send + 'a {
	self.build_and_store_pdu(pdu_builder, local)
		.map(|stored| stored.and_then(|(event_id, appended)| appended.map(|()| event_id)))
}

/// Builds and persists a locally authored room event, telling a failure after
/// storage apart from one before it.
///
/// An outer error means the event has no live timeline row after the failure;
/// a backfilled copy is history this send never appended, so it counts as none.
/// An inner error comes from work done after the event entered the timeline,
/// such as its side effects, so the event exists under the returned ID.
#[implement(super::Service)]
#[tracing::instrument(
	name = "build_and_append"
	level = "debug",
	skip(self, client_txn, state_lock),
	ret,
)]
pub async fn build_and_store_pdu(
	&self,
	pdu_builder: PduBuilder,
	Local {
		sender,
		room_id,
		client_txn,
		state_lock,
		ask_antispam,
	}: Local<'_>,
) -> Result<(OwnedEventId, Result)> {
	let (pdu, pdu_json) = self
		.build_pdu(pdu_builder, sender, room_id, state_lock)
		.await?;

	let event_id = pdu.event_id().to_owned();
	let local = Local {
		sender,
		room_id,
		client_txn,
		state_lock,
		ask_antispam,
	};

	let appended = self.append_signed_pdu(pdu, pdu_json, local).await;

	let Err(error) = appended else {
		return Ok((event_id, Ok(())));
	};

	if self.live_pdu_id(&event_id).await.is_some() {
		Ok((event_id, Err(error)))
	} else {
		Err(error)
	}
}

/// Builds and appends a client's message event, leaving the room unlocked while
/// its policy server signs it and the antispam receivers are asked about it.
///
/// The event's write records its ID as the transaction's response under
/// `scope`; if a relayed copy reached the live timeline first, finding it
/// records the same response.
///
/// A redaction, and a suspended sender's message the caller admitted to the
/// server's admins (`Message::admin_channel`), keep the state guard throughout,
/// as do other messages when no policy server signs and no receiver asks. Such
/// a send runs as `build_and_append_pdu_with` under one continuous hold, where
/// the receivers are asked about the message. The caller read under that guard
/// whether the room may take a suspended sender's message.
///
/// Otherwise the event is built under the state guard, which is released for
/// the signing and the receivers' round trips and taken again to store the
/// event beside whatever landed meanwhile; a receiver's refusal stores nothing
/// of the send, though a copy the policy server relayed back meanwhile stays
/// as any received event does. A redaction of the event accepted meanwhile
/// applies as the event is stored.
///
/// A change of room state or of its policy server in that window discards the
/// event, which is built and signed again under the new guard without asking
/// the receivers again; the send guard keeps the room's message sends in order
/// across it.
#[implement(super::Service)]
#[tracing::instrument(
	name = "append_message",
	level = "debug",
	skip_all,
	fields(
		room_id = %txn.room_id,
	),
)]
pub async fn build_and_append_message(
	&self,
	Message { pdu_builder, txn, scope, admin_channel }: Message<'_>,
	state_lock: RoomMutexGuard,
	_send_lock: &SendGuard,
) -> Result<OwnedEventId> {
	let RoomTxn { user_id: sender, room_id, .. } = txn;
	let client_txn = Some(ClientTxn::Room(txn, scope));

	// Whether the sender may redact depends on the redacted event, not only on
	// room state.
	let windowed = pdu_builder.event_type != TimelineEventType::RoomRedaction;

	let outgoing = self
		.services
		.event_handler
		.outgoing_policy(room_id, &pdu_builder.event_type, pdu_builder.state_key.as_deref())
		.map(|outgoing| outgoing.filter(|_| windowed))
		.await;

	let check = windowed
		.and_then(|| self.services.antispam.event_check())
		.map_async(|check| self.services.antispam.sender_check(check, sender))
		.map(Option::flatten)
		.await;

	// MSC3823: a suspended sender's room stays eligible only while it is held.
	let held = admin_channel || (outgoing.is_none() && check.is_none());

	if held {
		let local = Local {
			sender,
			room_id,
			client_txn,
			state_lock: &state_lock,
			ask_antispam: check.is_some(),
		};

		return self
			.build_and_append_pdu_with(pdu_builder, local)
			.await;
	}

	let rebuild = pdu_builder.clone();
	let (pdu, pdu_json) = self
		.build_pdu(pdu_builder, sender, room_id, &state_lock)
		.await?;

	let redacts = self.check_signed_pdu(&pdu, sender).await?;

	let built = self
		.services
		.state
		.get_room_shortstatehash(room_id)
		.await?;

	drop(state_lock);

	let pdu_json = match &outgoing {
		| None => pdu_json,
		| Some(outgoing) =>
			self.services
				.event_handler
				.sign_outgoing_with(outgoing, pdu_json, &pdu)
				.boxed() // size firewall
				.await?,
	};

	// Asked once the policy server signs, so its refusal ends the send unasked.
	if let Some(check) = &check {
		self.services
			.antispam
			.check_sent_event(check, &pdu)
			.boxed() // size firewall
			.await?;
	}

	let state_lock = self.services.state.mutex.lock(room_id).await;

	// A server holding the event, its policy server among them, relayed it back.
	if let Some(pdu_id) = self.get_pdu_id(pdu.event_id()).await.present()? {
		return self
			.already_placed(&pdu, &pdu_id, client_txn)
			.await;
	}

	let current = self
		.services
		.state
		.get_room_shortstatehash(room_id)
		.await?;

	// Redacting the policy event changes the room's policy server, not its state.
	let moved = current != built
		|| self
			.services
			.event_handler
			.outgoing_policy(room_id, pdu.kind(), pdu.state_key())
			.map(|policy| policy != outgoing)
			.await;

	if moved {
		let local = Local {
			sender,
			room_id,
			client_txn,
			state_lock: &state_lock,
			ask_antispam: check.is_none(),
		};

		return self
			.build_and_append_pdu_with(rebuild, local)
			.boxed() // size firewall
			.await;
	}

	// Leaves that landed meanwhile stay beside the event, as on the receive path.
	let remaining = self
		.services
		.event_handler
		.compute_remaining_extremities(room_id, &pdu)
		.await?;

	// MSC1659: a redaction stored while the room was unlocked applies as the event
	// is placed.
	let (json, arrival) = self.redaction_on_arrival(&pdu, pdu_json).await?;

	let leaves = remaining
		.iter()
		.map(Borrow::borrow)
		.chain(once(pdu.event_id()));

	let signed = Signed {
		pdu: arrival.redacted().unwrap_or(&pdu),
		json,
		redacts: redacts.as_deref(),
		client_txn,
		arrival: Some(&arrival),
	};

	self.store_signed_pdu(signed, leaves, &state_lock)
		.boxed() // size firewall
		.await
}

/// Builds and signs a locally authored event under the room's state guard
/// without storing it.
///
/// Member content is held to the same rules a stored build applies, so a dry
/// run and a stored build agree for the same room state.
#[implement(super::Service)]
pub async fn build_pdu(
	&self,
	pdu_builder: PduBuilder,
	sender: &UserId,
	room_id: &RoomId,
	state_lock: &RoomMutexGuard,
) -> Result<(PduEvent, CanonicalJsonObject)> {
	let pdu_builder = if pdu_builder.event_type == TimelineEventType::RoomMember {
		self.sanitize_member_authorisation(pdu_builder, room_id)
			.await?
	} else {
		pdu_builder
	};

	self.create_hash_and_sign_event(pdu_builder, sender, room_id, state_lock)
		.await
}

/// Builds and signs a room's create event under the placeholder room's lock,
/// and persists it under its own room's lock.
///
/// A client that fixed the timestamp or named the room ID it expects has
/// predicted the hash, so a collision is refused. A collision on a
/// server-chosen timestamp is retried once with a nonce key in the content.
#[implement(super::Service)]
pub async fn build_and_append_create_pdu(
	&self,
	content: CanonicalJsonObject,
	sender: &UserId,
	timestamp: Option<MilliSecondsSinceUnixEpoch>,
	expected_room_id: Option<&str>,
) -> Result<OwnedEventId> {
	let collision = match (timestamp, expected_room_id) {
		| (None, None) => Collision::Retry,
		| (_, expected) => Collision::Refuse(expected),
	};

	self.build_and_append_create_pdu_with(content, sender, timestamp, collision)
		.await
}

/// Builds, signs, and persists a room's create event as
/// `build_and_append_create_pdu` does, under an explicit collision policy.
///
/// A `timestamp` of `None` takes the server's clock, and one more than a
/// minute ahead of it is refused. `collision` decides what a room ID an
/// earlier create already took does to this one.
#[implement(super::Service)]
// cross-crate codegen firewall
#[boxed]
#[tracing::instrument(
	name = "build_and_append_create"
	level = "debug",
	skip(self, content),
	ret,
)]
pub async fn build_and_append_create_pdu_with<'a>(
	&'a self,
	content: CanonicalJsonObject,
	sender: &'a UserId,
	timestamp: Option<MilliSecondsSinceUnixEpoch>,
	collision: Collision<'a>,
) -> Result<OwnedEventId> {
	if timestamp.is_some_and(ahead_of_clock) {
		return Err!(Request(InvalidParam(
			"The create event's timestamp is too far in the future."
		)));
	}

	let inputs = CreateInputs { sender, timestamp };
	let (pdu, pdu_json, state_lock) = self
		.hash_create_unique(&inputs, content, collision)
		.boxed() // query-depth firewall
		.await?;

	let local = Local {
		sender,
		room_id: room_id!("!thiswillbereplaced"),
		client_txn: None,
		state_lock: &state_lock,
		ask_antispam: false,
	};

	self.append_signed_pdu(pdu, pdu_json, local).await
}

fn ahead_of_clock(timestamp: MilliSecondsSinceUnixEpoch) -> bool {
	let at = Duration::from_millis(timestamp.get().into());

	at > now().saturating_add(CREATE_TIMESTAMP_SKEW)
}

/// Returns the create event chosen under the collision policy, and its JSON,
/// with its room's state lock held.
///
/// The lock is taken before the collision check and held through the create's
/// write, so no join installs the room's state in between. The placeholder
/// room's state lock is released before waiting for it.
#[implement(super::Service)]
async fn hash_create_unique(
	&self,
	inputs: &CreateInputs<'_>,
	content: CanonicalJsonObject,
	collision: Collision<'_>,
) -> Result<(PduEvent, CanonicalJsonObject, RoomMutexGuard)> {
	let (pdu, pdu_json) = self.hash_create_content(inputs, &content).await?;

	if let Collision::Refuse(Some(expected)) = collision
		&& pdu.room_id.as_str() != expected
	{
		return Err!(Request(InvalidParam(
			"The create event hashes to a different room ID than expected."
		)));
	}

	let room_lock = self.services.state.mutex.lock(&pdu.room_id).await;
	let collided = matches!(collision, Collision::Retry) && self.room_id_taken(&pdu).await?;

	if !collided {
		return Ok((pdu, pdu_json, room_lock));
	}

	drop(room_lock);
	let content = with_nonce(content);
	let (pdu, pdu_json) = self.hash_create_content(inputs, &content).await?;
	let room_lock = self.services.state.mutex.lock(&pdu.room_id).await;

	Ok((pdu, pdu_json, room_lock))
}

/// Builds and hashes a create event under the placeholder room's state lock,
/// released on return.
///
/// An upgrade can hold the candidate room's lock while waiting for the
/// placeholder's, so the caller must wait for the candidate without holding
/// the placeholder.
#[implement(super::Service)]
async fn hash_create_content(
	&self,
	CreateInputs { sender, timestamp }: &CreateInputs<'_>,
	content: &CanonicalJsonObject,
) -> Result<(PduEvent, CanonicalJsonObject)> {
	let room_id = room_id!("!thiswillbereplaced");
	let state_lock = self.services.state.mutex.lock(room_id).await;
	let pdu_builder = PduBuilder {
		event_type: TimelineEventType::RoomCreate,
		content: Raw::new(content)?,
		state_key: Some(StateKey::new()),
		timestamp: *timestamp,
		..Default::default()
	};

	self.create_hash_and_sign_event(pdu_builder, sender, room_id, &state_lock)
		.await
}

fn with_nonce(mut content: CanonicalJsonObject) -> CanonicalJsonObject {
	let nonce = CanonicalJsonValue::String(random_string(NONCE_LENGTH));

	content.insert(NONCE_KEY.into(), nonce);
	content
}

/// Under the event's room's state guard, validates and persists an event built
/// by `create_hash_and_sign_event`.
///
/// Before the event is stored, the room's policy server checks and signs it,
/// and then the antispam receivers are asked about it when `local` says so. A
/// fresh append stores it with its federation record, so an error from a
/// timeline effect after storage is returned for an event already in the room;
/// an event another path placed first gets the record in a write of its own.
#[implement(super::Service)]
// cross-crate codegen firewall, size firewall
#[boxed]
#[tracing::instrument(
	name = "append_signed"
	level = "debug",
	skip(self, pdu_json, client_txn, state_lock),
	ret,
)]
async fn append_signed_pdu<'a>(
	&'a self,
	pdu: PduEvent,
	pdu_json: CanonicalJsonObject,
	Local {
		sender,
		client_txn,
		state_lock,
		ask_antispam,
		..
	}: Local<'a>,
) -> Result<OwnedEventId> {
	let redacts = self.check_signed_pdu(&pdu, sender).await?;

	let pdu_json = self.with_policy_signature(pdu_json, &pdu).await?;

	// Membership has callbacks of its own.
	let asked = ask_antispam && *pdu.kind() != TimelineEventType::RoomMember;

	if let Some(check) = asked.and_then(|| self.services.antispam.event_check()) {
		self.ask_receivers(check, sender, &pdu)
			.boxed() // size firewall
			.await?;
	}

	let signed = Signed {
		pdu: &pdu,
		json: pdu_json,
		redacts: redacts.as_deref(),
		client_txn,
		arrival: None,
	};

	// The event cites the room's forward extremities and takes their place.
	self.store_signed_pdu(signed, once(pdu.event_id()), state_lock)
		.await
}

/// Refuses a local event this server never lets out: a forbidden change to
/// the admins room, or a redaction its sender may not make.
///
/// Both checks read room state, so they run under the state guard the event
/// was built under. Returns a redaction's target, resolved once for the check
/// and the store.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip_all)]
async fn check_signed_pdu(
	&self,
	pdu: &PduEvent,
	sender: &UserId,
) -> Result<Option<OwnedEventId>> {
	if self
		.services
		.admin
		.is_admin_room(pdu.room_id())
		.await
	{
		self.check_pdu_for_admin_room(pdu, sender)
			.boxed() // cold arm: admin room
			.await?;
	}

	let redacts = self.redaction_target(pdu).await?;

	if let Some(redacts) = redacts.as_deref() {
		self.check_redaction_authorized(pdu, redacts)
			.boxed() // query-depth firewall
			.await?;
	}

	Ok(redacts)
}

/// Asks the antispam receivers about a local sender's event, unless the
/// sender is an admin.
///
/// A deny, or a receiver failing closed, refuses the event.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip_all)]
async fn ask_receivers(&self, check: EventCheck, sender: &UserId, pdu: &PduEvent) -> Result {
	let antispam = &self.services.antispam;
	let Some(check) = antispam.sender_check(check, sender).await else {
		return Ok(());
	};

	antispam.check_sent_event(&check, pdu).await
}

/// Stores a checked and signed event under the room's state guard and the
/// evaluation guards for the event and any redaction target, with the record
/// handing it to the room's servers and the target member's.
///
/// `leaves` replace the room's forward extremities. A create event naming a
/// room already held is refused as in use. An event another path placed first
/// in the live timeline gets that record before its ID is returned; one placed
/// as backfilled history is a conflict. None of these stores the event or
/// its state.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip_all)]
async fn store_signed_pdu<'a, Leaves>(
	&'a self,
	Signed {
		pdu,
		json: pdu_json,
		redacts,
		client_txn,
		arrival,
	}: Signed<'a>,
	leaves: Leaves,
	state_lock: &'a RoomMutexGuard,
) -> Result<OwnedEventId>
where
	Leaves: Iterator<Item = &'a EventId> + Send + 'a,
{
	// A hashed room ID names its create event, so the reservation refuses a
	// repeated create before the claim would answer it as relayed.
	//TODO: Use proper room version here
	if *pdu.kind() == TimelineEventType::RoomCreate && pdu.room_id().server_name().is_none() {
		self.reserve_room_id(pdu).await?;
	}

	// A server the event was disclosed to may have relayed it back meanwhile.
	let (_events, placed) = self
		.lock_event_and_target(pdu.event_id(), redacts)
		.await?;

	if let Some(pdu_id) = placed {
		return self
			.already_placed(pdu, &pdu_id, client_txn)
			.await;
	}

	// The event's state commits in its write, which installs it as the room's.
	let state = self
		.services
		.state
		.prepare_local_state(pdu)
		.await?;

	let append = Append {
		pdu,
		pdu_json,
		leafs: leaves,
		install: Install::Local(state),
		client_txn,
		audience: Some(Audience::RoomAndTarget),
		state_lock,
		arrival,
	};

	self.append_pdu_with(append)
		.boxed() // size firewall
		.await?;

	Ok(pdu.event_id().to_owned())
}

/// Resolves a redaction's target under its room's rules.
///
/// Other event kinds return `None` without reading the room's rules.
#[implement(super::Service)]
#[tracing::instrument(level = "trace", skip_all)]
pub(crate) async fn redaction_target<Pdu>(&self, pdu: &Pdu) -> Result<Option<OwnedEventId>>
where
	Pdu: Event,
{
	if *pdu.kind() != TimelineEventType::RoomRedaction {
		return Ok(None);
	}

	let room_rules = self
		.services
		.state
		.get_room_version_rules(pdu.room_id())
		.await?;

	Ok(pdu.redacts_id(&room_rules))
}

/// Answers a local send whose event another path placed in the timeline first.
///
/// A copy relayed into the live timeline is the event sent. For it, the
/// federation record, with the audience a stored send names, and any client
/// transaction answer commit in one write before the send returns the event
/// ID. The record names the room's state under the state lock the caller holds.
/// A backfilled copy is history whose live append never happened here, so the
/// send fails without writing anything.
#[implement(super::Service)]
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		event_id = %pdu.event_id(),
	),
)]
pub(super) async fn already_placed(
	&self,
	pdu: &PduEvent,
	pdu_id: &RawPduId,
	client_txn: Option<ClientTxn<'_>>,
) -> Result<OwnedEventId> {
	if matches!(pdu_id, RawPduId::Backfilled(_)) {
		return Err!(Conflict("The event is already in the room's history."));
	}

	let event_id = pdu.event_id();
	let version = self
		.services
		.manifold
		.pointer(pdu.room_id())
		.await?;

	let answered = self.answered(self.db.db.txn(), event_id, client_txn);

	// Ingress retired this count under the same room state lock.
	let (txn, staging) = self
		.services
		.obligations
		.staging(None)
		.federation_in(answered, pdu_id, Audience::RoomAndTarget, version);

	txn.execute();
	drop(staging);

	Ok(event_id.to_owned())
}

/// Stages the answer to a send's client transaction, if any, in `txn`.
///
/// Ingress stored a relayed copy without the request, so the answer is a late
/// write.
#[implement(super::Service)]
fn answered(&self, mut txn: Txn, event_id: &EventId, client_txn: Option<ClientTxn<'_>>) -> Txn {
	if let Some(client_txn) = client_txn {
		self.services
			.transaction_ids
			.add_client_txnid_batch(&mut txn, client_txn, event_id.as_bytes());
	}

	txn
}

/// Has the room's policy server, if any, sign an event before it is federated.
///
/// Per [MSC4284](https://github.com/matrix-org/matrix-spec-proposals/pull/4284)
/// a refusal is an error. So is a policy server that gives no verdict, unless
/// `fail_open` is set or the event is a leave, a kick or a ban.
#[implement(super::Service)]
#[tracing::instrument(skip_all, level = "debug")]
async fn with_policy_signature(
	&self,
	pdu_json: CanonicalJsonObject,
	pdu: &PduEvent,
) -> Result<CanonicalJsonObject> {
	self.services
		.event_handler
		.sign_outgoing_pdu(pdu_json, pdu)
		.boxed() // size firewall
		.await
}

/// Allocates the short ID of a room named by its create event's hash.
///
/// A room whose create is placed, or whose state a join installed, is refused
/// rather than merged into. A short ID alone is a reservation whose create
/// never committed, which this create takes over.
#[implement(super::Service)]
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		room_id = %create.room_id,
	),
)]
async fn reserve_room_id(&self, create: &PduEvent) -> Result {
	if self.room_id_taken(create).await? {
		return Err!(Request(RoomInUse("A room with this create event already exists.")));
	}

	self.services
		.short
		.get_or_create_shortroomid(&create.room_id)
		.await?;

	Ok(())
}

/// Reports whether the room the hashed create event `create` names is taken:
/// its create placed, or its state installed, as by a join that stored the
/// create only as an outlier.
///
/// The create commits in its own write, so its room's short ID alone, which
/// commits ahead of it, does not take the room.
#[implement(super::Service)]
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		room_id = %create.room_id,
	),
	ret,
)]
async fn room_id_taken(&self, create: &PduEvent) -> Result<bool> {
	let placed = self
		.get_pdu_id(&create.event_id)
		.map(NotFound::optional);

	let installed = self
		.services
		.state
		.get_room_shortstatehash(&create.room_id)
		.map(NotFound::optional);

	let (placed, installed) = try_join(placed, installed).await?;

	Ok(placed.is_some() || installed.is_some())
}

#[implement(super::Service)]
// cross-crate codegen firewall, size firewall
#[boxed]
#[tracing::instrument(
	name = "sanitize_member_authorisation",
	skip_all,
	level = "debug"
)]
async fn sanitize_member_authorisation<'a>(
	&'a self,
	pdu_builder: PduBuilder,
	room_id: &'a RoomId,
) -> Result<PduBuilder> {
	let content: RoomMemberEventContent = pdu_builder.content.deserialize_as_unchecked()?;

	let Some(authorising_user) = &content.join_authorized_via_users_server else {
		return Ok(pdu_builder);
	};

	if content.membership != MembershipState::Join {
		return Err!(Request(BadJson(
			"join_authorised_via_users_server is only for member joins"
		)));
	}

	if !self
		.admits_restricted_join(pdu_builder.state_key.as_deref(), room_id)
		.await
	{
		let content = without_authorising_user(pdu_builder.content.deserialize()?);
		let content = Raw::new(&content)?;

		return Ok(PduBuilder { content, ..pdu_builder });
	}

	if !self
		.services
		.globals
		.user_is_local(authorising_user)
	{
		return Err!(Request(InvalidParam(
			"Authorising user does not belong to this homeserver"
		)));
	}

	Ok(pdu_builder)
}

/// Whether the state key's user joins by the allow rule, which needs an authorising user.
///
/// A user already joined or invited joins without one. Anyone else qualifies
/// only through membership of a room the current join rule allows, and a rule
/// that is not restricted allows none.
#[implement(super::Service)]
#[tracing::instrument(skip_all, level = "trace")]
async fn admits_restricted_join(&self, state_key: Option<&str>, room_id: &RoomId) -> bool {
	let Some(user_id) = state_key.and_then(|key| <&UserId>::try_from(key).ok()) else {
		return false;
	};

	let joined_or_invited = self
		.services
		.state_cache
		.user_membership(user_id, room_id)
		.map(|state| matches!(state, Some(MembershipState::Join | MembershipState::Invite)))
		.await;

	if joined_or_invited {
		return false;
	}

	let rule = self
		.services
		.state_accessor
		.get_join_rules(room_id)
		.await;

	self.services
		.state_cache
		.is_joined_any(user_id, rule.allowed_room_ids())
		.await
}

fn without_authorising_user(mut content: CanonicalJsonObject) -> CanonicalJsonObject {
	content.remove("join_authorised_via_users_server");
	content
}

#[implement(super::Service)]
#[tracing::instrument(skip_all, level = "debug")]
async fn check_pdu_for_admin_room<Pdu>(&self, pdu: &Pdu, sender: &UserId) -> Result
where
	Pdu: Event,
{
	match pdu.kind() {
		| TimelineEventType::RoomEncryption => {
			return Err!(Request(Forbidden(error!("Encryption not supported in admins room."))));
		},
		| TimelineEventType::RoomMember => {
			self.check_admin_room_member(pdu, sender).await?;
		},
		| _ => {},
	}

	Ok(())
}

/// Refuses a leave or ban that would take the server user, or the last active
/// admin, out of the admins room.
///
/// Deactivation runs the same last-admin check under this room's state lock;
/// see `lock_admin_room`.
#[implement(super::Service)]
async fn check_admin_room_member<Pdu>(&self, pdu: &Pdu, sender: &UserId) -> Result
where
	Pdu: Event,
{
	let content: RoomMemberEventContent = pdu.get_content()?;

	let (server_user_refusal, last_admin_refusal) = match content.membership {
		| MembershipState::Leave => (
			"Server user cannot leave the admins room.",
			"Last admin cannot leave the admins room.",
		),
		| MembershipState::Ban if pdu.state_key().is_some() => (
			"Server cannot be banned from admins room.",
			"Last admin cannot be banned from admins room.",
		),
		| _ => return Ok(()),
	};

	// A key that is no user ID names no admin; the auth rules refuse it later.
	let Ok(target) = pdu
		.state_key()
		.filter(|v| v.starts_with('@'))
		.map_or(Ok(sender), TryInto::try_into)
	else {
		return Ok(());
	};

	if target == self.services.globals.server_user {
		return Err!(Request(Forbidden(error!("{server_user_refusal}"))));
	}

	if self
		.services
		.admin
		.user_is_last_admin(target)
		.boxed() // cold arm: admin membership check
		.await
	{
		return Err!(Request(Forbidden(error!("{last_admin_refusal}"))));
	}

	Ok(())
}

#[implement(super::Service)]
#[tracing::instrument(skip_all, level = "debug")]
async fn check_redaction_authorized<Pdu>(&self, pdu: &Pdu, redacts_id: &EventId) -> Result
where
	Pdu: Event,
{
	self.services
		.state_accessor
		.user_can_redact(redacts_id, pdu.sender(), pdu.room_id(), false)
		.await?
		.into_option()
		.ok_or_else(|| err!(Request(Forbidden("User cannot redact this event."))))
}
