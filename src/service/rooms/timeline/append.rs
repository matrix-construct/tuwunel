//! Appends authenticated events to room timelines and applies their side effects.
//!
//! Accepted events are assigned a normal stream count and committed to the
//! timeline together with the room state they install. Subsequent
//! cache, indexing, notification, and membership effects are coordinated here.

mod install;
mod member;

use std::iter::once;

use ruma::{
	CanonicalJsonObject, CanonicalJsonValue, EventId, OwnedEventId, RoomId, UserId,
	events::{
		StateEventType, TimelineEventType, receipt::ReceiptThread, relation::RelationType,
		room::member::MembershipState,
	},
};
use tuwunel_core::{
	Result, boxed,
	config::Push,
	debug_warn, err, error, implement,
	utils::{
		BoolExt, OptionExt,
		result::{LogErr, NotFound},
	},
};
use tuwunel_database::Txn;
use tuwunel_matrix::{
	event::Event,
	pdu::{PduCount, PduEvent, PduId, RawPduId},
	room::state::resolution::{FetchState, StateMap},
};

use self::{install::Installing, member::PreparedMember};
use super::{
	BorrowedText, MessageBody, RoomMutexGuard, bias_count,
	redact::{Arrival, Redaction, StagingContext},
};
use crate::{
	admin::CommandInput,
	pusher::{Counters, Placed, Reset},
	rooms::{
		manifold::{Before, Prepared},
		obligations::{Audience, Effect, Staging},
		pdu_metadata::declared,
		read_receipt::PrivateRead,
		search::indexes,
		short::{ShortEventId, ShortStateHash},
		state::{HeldState, JoinedState, Joins, LocalState, Replay},
	},
	transaction_ids::ClientTxn,
};

/// Inputs for admitting an accepted federated event to the timeline.
///
/// The event commits its state in its own write.
pub(crate) struct Incoming<'a, Leafs> {
	/// Event being admitted.
	pub(crate) pdu: &'a PduEvent,

	/// Canonical event representation.
	pub(crate) pdu_json: CanonicalJsonObject,

	/// Replacement forward extremities.
	pub(crate) new_room_leafs: Leafs,

	/// The event's prepared state, committed with its row.
	pub(crate) state: IncomingState<'a>,

	/// Guard serializing the room's state transition.
	pub(crate) state_lock: &'a RoomMutexGuard,

	/// The redactions pending for the event; when one applies, `pdu` and
	/// `pdu_json` are as it leaves them.
	pub(crate) arrival: &'a Arrival,
}

/// An accepted federated event's state, prepared under the room's state lock
/// and staged in the event's write.
///
/// All of it commits with the event: the event's association with its states,
/// the replay's memberships, and each state that is new. A new room state brings
/// the room's pointer with it.
pub(crate) struct IncomingState<'a> {
	/// The event's short ID.
	pub(crate) shorteventid: ShortEventId,

	/// The state before the event, associated with it in its write.
	pub(crate) before: Before,

	/// The room's next state, when the event moves the room's state.
	pub(crate) after: Option<StateAfter>,

	/// The membership transitions the next state adds, to replay.
	///
	/// The event's own member is left out: the append applies that member's
	/// transition at the event's position.
	pub(crate) replay: Option<Replay<'a>>,

	/// The joined-member changes push evaluates the event against.
	///
	/// For a member event, push includes the target's membership change even
	/// though the replay skips that user.
	pub(crate) joins: Joins<'a>,

	/// Whether the event leaves the soft-failed set, its markers deleted in its
	/// write.
	pub(crate) promoted: bool,
}

/// The room's next state as an accepted federated event leaves it.
///
/// It need not be the state after the event at the event's own position: a
/// resolution with another branch can keep the event's cell from it or bring
/// other cells in.
pub(crate) struct StateAfter {
	/// The next state, against the room's current one.
	pub(crate) state: Prepared,

	/// Whether it is the event's own state too, which its association records.
	pub(crate) recorded: bool,
}

/// A remote join's two state transitions, prepared under the room's state lock
/// and staged in the join's write.
///
/// The response's state replaces the room's committed state, then the join
/// applies on it. The membership replay of the response's state, the join's own
/// state and the room's state pointer commit with the join.
pub(crate) struct JoinState<'a> {
	/// The join's own state, applied on the response's state.
	pub(crate) joined: JoinedState,

	/// The room state the response names, the join's state before it, which the
	/// join's readers see.
	pub(crate) state: &'a StateMap<OwnedEventId>,

	/// The membership transitions the response's state adds, the joiner left
	/// out.
	pub(crate) replay: Replay<'a>,

	/// The joined-member changes push evaluates the join against.
	pub(crate) joins: Joins<'a>,
}

/// Inputs for placing an accepted event in the timeline.
///
/// The caller has authenticated the event. A local request's client
/// transaction, when given, is answered in the same write that places the
/// event, so the two commit together.
pub(super) struct Append<'a, Leafs> {
	pub(super) pdu: &'a PduEvent,
	pub(super) pdu_json: CanonicalJsonObject,

	/// Replacement forward extremities.
	pub(super) leafs: Leafs,

	/// The room state the event installs.
	pub(super) install: Install<'a>,

	/// The local request's transaction, answered with the event's ID in the
	/// event's own write.
	pub(super) client_txn: Option<ClientTxn<'a>>,

	/// The servers a locally built event goes to, whose federation record
	/// commits in the event's own write. An event a peer sent has none, so it
	/// is never sent back.
	pub(super) audience: Option<Audience>,

	/// Guard serializing the room's state transition.
	pub(super) state_lock: &'a RoomMutexGuard,

	/// The pending redactions the event met, whose rows its write deletes.
	pub(super) arrival: Option<&'a Arrival>,
}

/// The room state an appended event installs.
///
/// What it holds is staged in the event's own write, and the room's state
/// pointer moves in that write alone.
pub(super) enum Install<'a> {
	/// Installs nothing: the room's state pointer stays as it is.
	Bare,

	/// A local event's state, staged in the event's own write.
	Local(LocalState),

	/// An accepted federated event's state, staged in the event's own write.
	Incoming(IncomingState<'a>),

	/// A remote join's state, staged in the join's own write.
	Join(Box<JoinState<'a>>), // size firewall: held across the append's awaits
}

/// An accepted event's write: the event's own rows and records, and what a
/// local request adds to them.
///
/// `client_txn` and `audience` each add a record of their own to the write:
/// the request's answer, and the event's federation record.
pub(super) struct Placement<'a> {
	pub(super) pdu_id: &'a RawPduId,
	pub(super) pdu: &'a PduEvent,
	pub(super) json: &'a CanonicalJsonObject,

	/// The local request's transaction, answered with the event's ID.
	pub(super) client_txn: Option<ClientTxn<'a>>,

	/// The servers a locally built event goes to.
	pub(super) audience: Option<Audience>,

	/// The room's state once the write commits, which the event's federation
	/// and appservice records name.
	pub(super) version: Option<ShortStateHash>,
}

/// The same user's join a member event replaces, when the event is itself a
/// join, as a profile change is, with that join's stream position when
/// readable.
///
/// `None` means the event replaced no join; `Some(None)` means it replaced one
/// whose position is unavailable, such as an outlier.
pub(super) type ReplacedJoin = Option<Option<PduCount>>;

/// Appends an accepted incoming event whose state the caller prepared.
///
/// The event's write commits its association with the state before it and its
/// membership replay, as [`Self::append_pdu`] describes for the rest. When the
/// event brings new state, that state commits in the same write, with the room's
/// pointer if it is the room's.
/// The same write deletes the event's pending redactions and, when one applies
/// and the original is retained, stores that original (MSC1659).
#[implement(super::Service)]
#[tracing::instrument(
	name = "append_incoming",
	level = "debug",
	skip_all,
	ret(Debug)
)]
pub(crate) async fn append_incoming_pdu<'a, Leafs>(
	&'a self,
	Incoming {
		pdu,
		pdu_json,
		new_room_leafs,
		state,
		state_lock,
		arrival,
	}: Incoming<'a, Leafs>,
) -> Result<RawPduId>
where
	Leafs: Iterator<Item = &'a EventId> + Send + 'a,
{
	self.append_pdu_with(Append {
		pdu,
		pdu_json,
		leafs: new_room_leafs,
		install: Install::Incoming(state),
		client_txn: None,
		audience: None,
		state_lock,
		arrival: Some(arrival),
	})
	.await
}

/// Persists an authenticated event and applies its timeline side effects.
///
/// This method performs no authentication. One transaction commits the
/// accepted row, event mapping, outlier removal and timestamp index, the
/// references to the event's predecessors, the replacement of the room's
/// forward extremities by `leafs`, the event's relations and thread recording,
/// a member event's membership transition with its account data copies, and
/// records of the search work of a message or a topic and of the appservice
/// handoff of an event a registration may receive. That search and appservice
/// work runs after the event's count retires. The room's state pointer stays as
/// it is. A failed read of the old extremities or of that pointer returns its
/// error with none of that transaction written.
///
/// A member event's transition is prepared before the transaction; a failed
/// preparation skips only the transition, and its error is returned after the
/// event is stored. A thread root that cannot be read leaves the reply stored
/// outside its thread, and its read error is returned when no later effect
/// returns one. The in-memory work after the commit (clearing cached appservice
/// answers, queueing a departure's LiveKit kick and an invite's auto-accept,
/// cache eviction) runs before the event's stream count retires.
#[implement(super::Service)]
pub fn append_pdu<'a, Leafs>(
	&'a self,
	pdu: &'a PduEvent,
	pdu_json: CanonicalJsonObject,
	leafs: Leafs,
	state_lock: &'a RoomMutexGuard,
) -> impl Future<Output = Result<RawPduId>> + Send + 'a
where
	Leafs: Iterator<Item = &'a EventId> + Send + 'a,
{
	self.append_pdu_with(Append {
		pdu,
		pdu_json,
		leafs,
		install: Install::Bare,
		client_txn: None,
		audience: None,
		state_lock,
		arrival: None,
	})
}

/// Persists a local event and its prepared state in one write.
///
/// The event commits with its association with the state before it. When it
/// changes the room's state, the new version and the room's pointer to it commit
/// in the same write. `state` was prepared under the state lock `state_lock`
/// holds.
#[implement(super::Service)]
pub fn append_local_pdu<'a, Leafs>(
	&'a self,
	pdu: &'a PduEvent,
	pdu_json: CanonicalJsonObject,
	leafs: Leafs,
	state: LocalState,
	state_lock: &'a RoomMutexGuard,
) -> impl Future<Output = Result<RawPduId>> + Send + 'a
where
	Leafs: Iterator<Item = &'a EventId> + Send + 'a,
{
	self.append_pdu_with(Append {
		pdu,
		pdu_json,
		leafs,
		install: Install::Local(state),
		client_txn: None,
		audience: None,
		state_lock,
		arrival: None,
	})
}

/// Persists a local user's remote join and the room state its send_join
/// response gave, in one write.
///
/// No part of the room's state is installed without the join: the response's
/// state with its membership replay, the join's change to that state, the join's
/// association and the room's state pointer all commit with it. The write is indexed from the start, since the replay
/// queues a row per member and the join's recount reads through them. `join`
/// was prepared under the state lock `state_lock` holds.
#[implement(super::Service)]
pub(crate) fn append_join_pdu<'a, Leafs>(
	&'a self,
	pdu: &'a PduEvent,
	pdu_json: CanonicalJsonObject,
	leafs: Leafs,
	join: JoinState<'a>,
	state_lock: &'a RoomMutexGuard,
) -> impl Future<Output = Result<RawPduId>> + Send + 'a
where
	Leafs: Iterator<Item = &'a EventId> + Send + 'a,
{
	self.append_pdu_with(Append {
		pdu,
		pdu_json,
		leafs,
		install: Install::Join(Box::new(join)),
		client_txn: None,
		audience: None,
		state_lock,
		arrival: None,
	})
}

/// Persists an authenticated event as `append_pdu` does, answering the local
/// request's transaction, if any, and staging the event's federation record for
/// its audience, if any, in the event's own write.
///
/// A retry of that transaction then finds the event's ID, and the event is
/// handed to its audience and to the appservices it concerns, whenever the
/// event exists, including when a later timeline effect returns an error. A
/// redaction letting its target root a thread adopts the target's replies once
/// its count retires, or leaves that to the runner when an effect fails. A
/// refused install, or a failed read of the room's state for an install that
/// names none, returns its error before the event's count, with none of the write
/// committed.
#[implement(super::Service)]
// Box the append future to prevent caller stack overflow in debug builds.
#[boxed(debug)]
#[tracing::instrument(name = "append", level = "debug", skip_all, ret(Debug))]
pub(super) async fn append_pdu_with<'a, Leafs>(
	&'a self,
	Append {
		pdu,
		pdu_json,
		leafs,
		install,
		client_txn,
		audience,
		state_lock,
		arrival,
	}: Append<'a, Leafs>,
) -> Result<RawPduId>
where
	Leafs: Iterator<Item = &'a EventId> + Send + 'a,
{
	// Coalesce database writes for the remainder of this scope.
	let _cork = self.db.db.cork_and_flush();

	let shortroomid = self
		.services
		.short
		.get_shortroomid(pdu.room_id())
		.await
		.map_err(|_| err!(Database("Room does not exist")))?;

	let (pdu_json, replaced_join) = self.read_replaced(pdu, pdu_json, &install).await;

	let txn = self.services.pdu_metadata.stage_referenced(
		install.txn(&self.db.db),
		pdu.room_id(),
		pdu.prev_events().map(AsRef::as_ref),
	);

	// Read the leaves before the count, so a read error leaves this batch uncommitted.
	let txn = self
		.services
		.state
		.stage_forward_extremities(txn, pdu.room_id(), leafs, state_lock)
		.await?;

	let (room_id, user_id) = (pdu.room_id(), pdu.sender());

	let replaced = install.replaces_room_state();

	// Before the insert lock, so no other append waits on these reads. The pointer's
	// error refuses the event, so it comes before a remote member's stub is created.
	let unnamed = self.unnamed_state(room_id, &install).await?;
	let member = self
		.prepare_member(pdu, replaced_join, install.view())
		.await;

	// A failed preparation skips the membership transition; its error returns
	// after the commit.
	let (member, member_prepared) =
		member.map_or_else(|error| (None, Err(error)), |member| (member, Ok(())));

	let insert_lock = self.mutex_insert.lock(room_id).await;

	// Backfill and purge place and remove events under the insert lock, so the
	// events these reads find stand until the write; no count is held yet.
	let related = self.related(pdu, shortroomid).await?;
	let sender_read = self.sender_read_thread(pdu).await?;
	let departed = member
		.as_ref()
		.and_then(PreparedMember::departed)
		.into_iter()
		.chain(install.departed());

	// Push and a redaction's refund select the counter locks, which precede the
	// replay's staging, so both read the members the replay changes from its
	// preparation.
	let push = self
		.services
		.pusher
		.evaluate(pdu, departed, install.joins(), install.view())
		.await;

	let redaction = self
		.prepare_redaction(pdu, shortroomid, install.joins())
		.await;

	// Lock before taking the count, so each pair's resets, notifications and
	// refunds commit in count order.
	let prepared = redaction.as_ref().ok().and_then(Option::as_ref);
	let notified = once((room_id.to_owned(), user_id.to_owned()))
		.chain(push.notified(room_id))
		.chain(prepared.into_iter().flat_map(Redaction::notified));

	let highlighted = push.highlighted(room_id).chain(
		prepared
			.into_iter()
			.flat_map(Redaction::highlighted),
	);

	let counters = self
		.services
		.pusher
		.lock_counter_classes(notified, highlighted)
		.await;

	// The leaf account data locks, before any count, so no count waits on one.
	let (install, member) = self.read_copies(install, member).await;

	let installing = Installing {
		// The member's transition, staged after the replay, recounts over its rows.
		member_recounts: member.is_some(),
		shortroomid,
		pdu,
		state_lock,
	};

	// New state's or the replay's counts after every lock, so their permits
	// never wait on one, and before the event's count, so they sort first.
	let (txn, installed) = self
		.stage_install(txn, install, installing)
		.await?;

	let next_count = self.services.globals.next_count();
	let reset = sender_read.as_ref().map(|thread| Reset {
		user_id,
		room_id,
		thread,
		stamp: *next_count,
	});

	let txn = self
		.stage_sender_read(txn, pdu, reset, &counters)
		.await;

	let count = PduCount::Normal(*next_count);
	let pdu_id: RawPduId = PduId { shortroomid, count }.into();
	let (txn, threaded) = self.stage_related(txn, related, pdu_id, pdu);
	let (txn, pushed) = self
		.services
		.pusher
		.stage_push(txn, &counters, push, Placed { pdu, pdu_id })
		.await;

	let staging = self
		.services
		.obligations
		.staging(Some(next_count));

	let placement = Placement {
		pdu_id: &pdu_id,
		pdu,
		json: &pdu_json,
		client_txn,
		audience,
		version: installed.state.or(unnamed),
	};

	let (txn, staging) = self.append_txn(txn, placement, staging);
	let txn = match arrival {
		| Some(arrival) => self.stage_arrival(txn, arrival, pdu),
		| None => txn,
	};

	let (txn, staging, redacted) = match redaction {
		| Ok(Some(redaction)) =>
			self.stage_prepared_redaction(txn, redaction, &counters, staging, pdu)
				.await,
		| prepared => (txn, staging, prepared.map(|_| None)),
	};

	let (txn, member) = self.stage_member(txn, member, count).await;

	txn.execute();

	// In the commit's poll, the count unretired, so no wake precedes its row and
	// every email wake's frontier stays below the event's notification.
	self.services.pusher.wake(pushed);

	drop(counters);

	// After the commit, so an event that never commits clears nothing.
	self.services.pusher.clear_covered_pushes(reset);

	drop(insert_lock);

	// Before any await, so a cancelled append still drops the stale summary and signals.
	self.signal_state_change(pdu, replaced);

	if let Some(arrival) = arrival {
		self.release_pending(room_id, arrival);
	}

	// Before the count retires and wakes the obligations runner, so it reads no stale
	// appservice answer.
	if let Some(member) = member {
		self.finish_member(pdu, member).await;
	}

	// The event's push staged the badges of the local users the replay removed.
	if let Some(replay) = installed.replay {
		self.services
			.state
			.finish_replay(replay, (), |(), _| ())
			.await;
	}

	let effects = member_prepared.and(self.maybe_queue_admin_command(pdu).await);

	// Retires the new state's or the replay's oldest count, then the event's, which
	// wakes the runner for the records staged under it.
	drop(installed.count);
	drop(staging);

	// An effect's error takes precedence, so the thread's error it hides is logged.
	let adoption_root = effects.and(redacted).inspect_err(|_| {
		if let Err(error) = &threaded {
			debug_warn!(%error, "Reply left out of its thread");
		}
	})?;

	threaded?;

	// The runner would wait for the room's state lock held here, so adopting
	// now records the root's replies before any later reply.
	if let Some(root) = adoption_root {
		self.services
			.obligations
			.run_adoption(&root)
			.await
			.log_err()
			.ok();
	}

	Ok(pdu_id)
}

/// Fill a state event's `unsigned` from the event it replaced, and find the
/// position of the same user's join that a profile change replaces.
///
/// The replaced event is read once from the state before the event and is
/// dropped on return, so it holds no place across the append's later awaits.
/// For local and accepted federated events, the append has yet to store the
/// event's association with that state. On a branch, it can differ from the
/// room's current state.
#[implement(super::Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn read_replaced(
	&self,
	pdu: &PduEvent,
	pdu_json: CanonicalJsonObject,
	install: &Install<'_>,
) -> (CanonicalJsonObject, ReplacedJoin) {
	let state_key = pdu.state_key();
	let prev_state = state_key
		.map_async(|state_key| self.prev_state(pdu, state_key, install))
		.await
		.flatten();

	let pdu_json = if state_key.is_some() {
		with_prev_unsigned(pdu_json, prev_state.as_ref())
	} else {
		pdu_json
	};

	let replaced_join = self.replaced_join(pdu, prev_state.as_ref()).await;

	(pdu_json, replaced_join)
}

/// Reads the room's state for an install that names none, for the event's
/// records to name.
///
/// Such an install leaves the room's pointer as it is, and the caller's state
/// lock holds it still until the event's write, so the state read is the one the
/// event leaves. `None` means that the install names its own, or that the room
/// has no state.
#[implement(super::Service)]
pub(super) async fn unnamed_state(
	&self,
	room_id: &RoomId,
	install: &Install<'_>,
) -> Result<Option<ShortStateHash>> {
	install
		.names_state()
		.is_false()
		.then_async(|| self.services.manifold.pointer(room_id))
		.await
		.transpose()
		.map(Option::flatten)
}

#[implement(super::Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn prev_state(
	&self,
	pdu: &PduEvent,
	state_key: &str,
	install: &Install<'_>,
) -> Option<PduEvent> {
	let event_id = pdu.event_id();
	let event_type: StateEventType = pdu.kind().to_cow_str().into();
	let state_get = |before| {
		self.services
			.state_accessor
			.state_get(before, &event_type, state_key)
	};

	let replaced = match install {
		| Install::Local(state) => state_get(state.before()?).await,
		| Install::Incoming(state) => match &state.before {
			| Before::Committed(before) => state_get(*before).await,
			| Before::Staged { replaced, .. } =>
				self.get_pdu_from_shorteventid((*replaced)?).await,
		},
		| Install::Join(join) => {
			let held = HeldState {
				services: &self.services,
				ids: join.state,
			};

			held.get(event_type, state_key.into()).await
		},
		| Install::Bare => {
			let before = self
				.services
				.state
				.pdu_shortstatehash(event_id)
				.await
				.optional()
				.inspect_err(
					|error| debug_warn!(%event_id, %error, "State snapshot read failed."),
				)
				.ok()
				.flatten()?;

			state_get(before).await
		},
	};

	replaced
		.optional()
		.inspect_err(|error| debug_warn!(%event_id, %error, "Replaced state read failed."))
		.ok()
		.flatten()
}

/// Fill a state event's `unsigned` from the event it replaced.
///
/// Adds the replaced event's `prev_content`, `prev_sender` and
/// `replaces_state`, from which clients read a membership or other state
/// change. Content that is not an object is left out, and so is any
/// `prev_content` the event came with. A non-object `unsigned` is logged and
/// left as it is.
pub(super) fn with_prev_unsigned(
	mut pdu_json: CanonicalJsonObject,
	prev_state: Option<&PduEvent>,
) -> CanonicalJsonObject {
	let unsigned = pdu_json
		.entry("unsigned".into())
		.or_insert_with(|| CanonicalJsonValue::Object(CanonicalJsonObject::new()));

	match (unsigned, prev_state) {
		| (CanonicalJsonValue::Object(_), None) => {},
		| (CanonicalJsonValue::Object(unsigned), Some(prev_state)) =>
			replace_prev_state(unsigned, prev_state),
		| _ => error!("Invalid unsigned type in pdu."),
	}

	pdu_json
}

fn replace_prev_state(unsigned: &mut CanonicalJsonObject, prev_state: &PduEvent) {
	unsigned.remove("prev_content");
	unsigned.extend(prev_state_unsigned(prev_state));
}

fn prev_state_unsigned(
	prev_state: &PduEvent,
) -> impl Iterator<Item = <CanonicalJsonObject as IntoIterator>::Item> {
	let prev_content = prev_state
		.get_content()
		.map(CanonicalJsonValue::Object)
		.inspect_err(|error| {
			debug_warn!(
				event_id = %prev_state.event_id(),
				%error,
				"Replaced state has no readable content."
			);
		})
		.ok();

	let text = |value: &str| CanonicalJsonValue::String(value.to_owned()).into();

	[
		("prev_content", prev_content),
		("prev_sender", text(prev_state.sender().as_str())),
		("replaces_state", text(prev_state.event_id().as_str())),
	]
	.into_iter()
	.filter_map(|(key, value)| value.map(|value| (key.into(), value)))
}

/// The same user's join that a member event replaces, when the event is itself
/// a join, as a profile change is, with its stream position.
///
/// `prev_state` must come from the state before the event, never the state
/// cache, which a forced replay may have moved ahead of this append. Any other
/// event yields `None`. An outlier or a failed position read yields
/// `Some(None)`; a read failure is logged.
#[implement(super::Service)]
async fn replaced_join(&self, pdu: &PduEvent, prev_state: Option<&PduEvent>) -> ReplacedJoin {
	let user_id: &UserId = pdu.state_key()?.try_into().ok()?;
	let is_join = |event: &PduEvent| event.membership_for(user_id) == Some(MembershipState::Join);
	let replaced = prev_state.filter(|prev| is_join(prev) && is_join(pdu))?;
	let event_id = replaced.event_id();
	let position = self
		.get_pdu_count(event_id)
		.await
		.optional()
		.inspect_err(
			|error| debug_warn!(%event_id, %error, "Replaced join position read failed."),
		)
		.ok()
		.flatten();

	Some(position)
}

/// Returns what a sender reads by sending this event, `None` when that is
/// nothing.
///
/// A remote sender always reads the room with every thread, since nothing else
/// would ever delete the rows it left for a thread. A local sender does too,
/// unless an option is off. Without `push.send_clears_on_every_event`, they read
/// nothing by an event `keeps_sender_counts` names. Without
/// `push.send_clears_threads`, any other event reads only the timeline it
/// belongs to, or still the whole room when they leave it or knock.
///
/// # Errors
///
/// Returns an error when `keeps_sender_counts` does.
#[implement(super::Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn sender_read_thread(&self, pdu: &PduEvent) -> Result<Option<ReceiptThread>> {
	let sender = pdu.sender();

	if !self.services.globals.user_is_local(sender) {
		return Ok(Some(ReceiptThread::Unthreaded));
	}

	// One read for both, so a reload in between cannot mix old and new settings.
	let Push {
		send_clears_on_every_event,
		send_clears_threads,
		..
	} = self.services.config.push;

	if !send_clears_on_every_event && self.keeps_sender_counts(pdu).await? {
		return Ok(None);
	}

	let every_thread = send_clears_threads
		|| pdu
			.membership_for(sender)
			.is_some_and(|membership| membership != MembershipState::Join);

	if every_thread {
		return Ok(Some(ReceiptThread::Unthreaded));
	}

	let thread = self
		.services
		.threads
		.get_thread_id(pdu)
		.await
		.map_or(ReceiptThread::Main, ReceiptThread::Thread);

	Ok(Some(thread))
}

/// Whether an event leaves its sender's counts alone when not every event
/// clears them.
///
/// State events, redactions, reactions and edits do. Of the sender's own
/// membership, only a join while already joined does, as a profile change is:
/// joining clears what the invite counted. This server's own record says
/// whether the sender is joined, since the room's state can still hold a join
/// they have left.
///
/// # Errors
///
/// Returns an error when that record cannot be read, rather than clear counts
/// the event might leave alone.
#[implement(super::Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn keeps_sender_counts(&self, pdu: &PduEvent) -> Result<bool> {
	let sender = pdu.sender();

	match pdu.membership_for(sender) {
		| Some(MembershipState::Join) =>
			self.services
				.state_cache
				.try_is_joined(sender, pdu.room_id())
				.await,
		| Some(_) => Ok(false),
		| None => {
			let keeps = pdu.state_key().is_some()
				|| *pdu.kind() == TimelineEventType::RoomRedaction
				|| reacts_or_edits(pdu);

			Ok(keeps)
		},
	}
}

fn reacts_or_edits(pdu: &PduEvent) -> bool {
	declared(pdu)
		.map(|relation| relation.rel_type)
		.is_some_and(|kind| matches!(kind, RelationType::Annotation | RelationType::Replacement))
}

/// Stages the sender's own read of its event: the private marker at the event,
/// unannounced, and the reset of the sender's counts in the timelines the
/// reset names, read through the event.
///
/// The sending client then gets no notification for what it sent. Without a
/// reset, neither change is staged. The caller holds the sender's counters
/// through the commit.
#[implement(super::Service)]
async fn stage_sender_read(
	&self,
	txn: Txn,
	pdu: &PduEvent,
	reset: Option<Reset<'_>>,
	counters: &Counters,
) -> Txn {
	let Some(reset) = reset else {
		return txn;
	};

	let read = PrivateRead {
		room_id: reset.room_id,
		user_id: reset.user_id,
		count: reset.stamp,
		ts: pdu.origin_server_ts(),
		thread: reset.thread,
		announce: false,
	};

	// Unannounced, so the outcome carries no permit to keep through the commit.
	let (txn, _) = self
		.services
		.read_receipt
		.stage_private_read(txn, read, counters)
		.await;

	self.services
		.pusher
		.stage_reset(txn, counters, reset)
		.await
}

/// Stages a prepared redaction in the event's write, lending it the staging
/// guard.
///
/// The guard comes back whatever the redaction returns, so the caller keeps
/// the count unretired through the room state's install.
#[implement(super::Service)]
pub(super) async fn stage_prepared_redaction<'a>(
	&self,
	txn: Txn,
	redaction: Redaction,
	counters: &Counters,
	mut staging: Staging<'a>,
	reason: &PduEvent,
) -> (Txn, Staging<'a>, Result<Option<RawPduId>>) {
	let context = StagingContext { counters, staging: &mut staging, reason };

	let (txn, redacted) = self
		.stage_redaction(txn, redaction, context)
		.await;

	(txn, staging, redacted)
}

/// Whether a member event copies its user's push rule for the room's
/// predecessor: only a join that replaces none of the user's joins does.
///
/// The outer layer of `replaced_join` decides, so a join over an outlier join
/// is a profile change though its replaced position is unknown.
pub(super) fn copies_push_rule(
	membership: &MembershipState,
	replaced_join: ReplacedJoin,
) -> bool {
	*membership == MembershipState::Join && replaced_join.is_none()
}

/// Drops the room's cached space summary after a state event, a redaction or a
/// replacement of the room's current state, and signals its sticky events on a
/// replacement.
///
/// A redaction may empty a state event the summary was built from, such as the
/// one naming a child.
#[implement(super::Service)]
fn signal_state_change(&self, pdu: &PduEvent, replaced: bool) {
	let room_id = pdu.room_id();

	if pdu.state_key().is_some() || replaced || *pdu.kind() == TimelineEventType::RoomRedaction {
		self.services.spaces.cache_evict(room_id);
	}

	if replaced {
		self.services.sticky.state_changed(room_id);
	}
}

/// Queue an `m.room.message` event when it is an admin command.
///
/// The queued command carries the event's sender, so a handler can tell who
/// issued it, and the event's id, which its response replies to. A message
/// without a text body holds no command.
#[implement(super::Service)]
async fn maybe_queue_admin_command(&self, pdu: &PduEvent) -> Result {
	if *pdu.kind() != TimelineEventType::RoomMessage {
		return Ok(());
	}

	let Ok(MessageBody { body: Some(BorrowedText(body)) }) =
		serde_json::from_str(pdu.content().get())
	else {
		return Ok(());
	};

	if self
		.services
		.admin
		.is_admin_command(pdu, &body)
		.await
	{
		self.services.admin.command(CommandInput {
			command: body.into_owned(),
			reply_id: Some(pdu.event_id().into()),
			sender: Some(pdu.sender().into()),
		})?;
	}

	Ok(())
}

/// Stages an accepted event and its records in the event's transaction.
///
/// It stages the event's row, its id mappings, its timestamp index entry, its
/// sticky entry, its search, federation and appservice records and the local
/// request's transaction response. All of them ride the event's own write, so
/// they commit together.
#[implement(super::Service)]
pub(super) fn append_txn<'a>(
	&self,
	txn: Txn,
	placement: Placement<'_>,
	staging: Staging<'a>,
) -> (Txn, Staging<'a>) {
	debug_assert!(
		matches!(placement.pdu_id.pdu_count(), PduCount::Normal(_)),
		"PduCount not Normal"
	);

	let txn = self.stage_row(txn, &placement);
	let receiving = self.services.appservice.may_receive();

	stage_records(txn, placement, receiving, staging)
}

#[implement(super::Service)]
fn stage_row(
	&self,
	mut txn: Txn,
	&Placement { pdu_id, pdu, json, client_txn, .. }: &Placement<'_>,
) -> Txn {
	self.stage_json(&mut txn, pdu_id, json);
	txn.insert_raw(&self.db.eventid_pduid, pdu.event_id.as_bytes(), pdu_id);
	txn.del_raw(&self.db.eventid_outlierpdu, pdu.event_id.as_bytes());
	txn.put_raw(
		&self.db.roomid_tscount_pducount,
		(pdu.room_id(), u64::from(pdu.origin_server_ts), bias_count(pdu_id.count())),
		pdu_id.count(),
	);

	self.services.sticky.stage(&mut txn, pdu_id, pdu);

	if let Some(client_txn) = client_txn {
		self.services
			.transaction_ids
			.add_client_txnid_batch(&mut txn, client_txn, pdu.event_id.as_bytes());
	}

	txn
}

fn stage_records<'a>(
	mut txn: Txn,
	Placement { pdu_id, pdu, audience, version, .. }: Placement<'_>,
	receiving: bool,
	staging: Staging<'a>,
) -> (Txn, Staging<'a>) {
	let staging = stage_search(&mut txn, pdu_id, pdu, staging);
	let staging = stage_federation(&mut txn, pdu_id, audience, version, staging);
	let staging = stage_appservice(&mut txn, pdu_id, receiving, version, staging);

	(txn, staging)
}

/// Stages the search record of a message or a topic; other events stage none.
///
/// The runner indexes the event's words once the record's count retires.
fn stage_search<'a>(
	txn: &mut Txn,
	pdu_id: &RawPduId,
	pdu: &PduEvent,
	mut staging: Staging<'a>,
) -> Staging<'a> {
	if indexes(pdu.kind()) {
		staging.stage(txn, pdu_id, Effect::Search, &[]);
	}

	staging
}

/// Stages the federation record of a locally built event; an event a peer
/// sent has no audience and stages none.
///
/// The record names the room's state the event leaves, and the runner hands the
/// event to its audience once the record's count retires.
fn stage_federation<'a>(
	txn: &mut Txn,
	pdu_id: &RawPduId,
	audience: Option<Audience>,
	version: Option<ShortStateHash>,
	mut staging: Staging<'a>,
) -> Staging<'a> {
	if let Some(audience) = audience {
		staging.stage_federation(txn, pdu_id, audience, version);
	}

	staging
}

/// Stages the appservice record of an event a registration may receive,
/// local or sent by a peer.
///
/// The record names the room's state the event leaves, and the runner reads
/// which registrations the event concerns once the record's count retires.
fn stage_appservice<'a>(
	txn: &mut Txn,
	pdu_id: &RawPduId,
	receiving: bool,
	version: Option<ShortStateHash>,
	mut staging: Staging<'a>,
) -> Staging<'a> {
	if receiving {
		staging.stage_appservice(txn, pdu_id, version);
	}

	staging
}
