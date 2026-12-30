//! Membership-transition writes for the state cache.
//!
//! A transition is prepared, staged into a write, and finished after that write
//! commits. Preparation reads the rows' inputs and plans what a join copies
//! from its room's predecessor, then the copies are read under the user's
//! account data lock. Staging queues the paired membership rows and the copies.
//! If the update asks for it, staging then rebuilds the room's aggregates
//! through the same write, so the counts include the transition. Finishing
//! invalidates the room's cached appservice decisions after a rebuild, then runs
//! a departure's in-memory work.

mod prepare;

use std::{collections::BTreeSet, sync::Arc};

use futures::{Stream, TryStreamExt, future::try_join3};
use ruma::{
	EventId, OwnedServerName, RoomId, ServerName, UserId,
	events::{AnyStrippedStateEvent, room::member::RoomMemberEventContent},
	serde::Raw,
};
use tuwunel_core::{
	Result, error, implement,
	smallvec::SmallVec,
	utils::{
		result::{LogErr, NotFound},
		stream::{TryIgnore, TryReadyExt},
	},
};
use tuwunel_database::{Ignore, Interfix, Map, Txn, keyval::KeyBuf, serialize_key};
use tuwunel_matrix::PduCount;

use super::{FORGOTTEN_JOIN, FORGOTTEN_STATE, JoinEnd, copies::Copies};
use crate::account_data::Updating;

/// Optional stripped room state attached to invite and knock transitions.
///
/// `None` means the caller supplied no state, while `Some` can contain an empty
/// event vector. Invite and knock handling preserve an existing nonempty row
/// when no new state is supplied.
pub type StrippedRoomState = Option<Vec<Raw<AnyStrippedStateEvent>>>;

/// Servers a room's joined members are on.
///
/// The server scan removes each server already recorded for the room, leaving
/// exactly the servers to add.
type Servers = BTreeSet<OwnedServerName>;

/// Recorded servers no joined member is on.
///
/// A transition usually leaves none, or the one server a departure empties,
/// which the inline slot holds without allocating.
type StaleServers = SmallVec<[OwnedServerName; 1]>;

struct Invite<'a> {
	last_state: StrippedRoomState,
	invite_via: Option<Vec<OwnedServerName>>,
	invite_event: Option<&'a EventId>,
}

/// Parameters for one membership cache transition.
///
/// Borrowed identifiers remain valid only for the duration of the update. Owned
/// event data is consumed by the selected transition.
pub struct MembershipUpdate<'a, Count = PduCount> {
	/// Room whose membership changed.
	///
	/// Membership indexes and aggregate counts are updated for this room.
	pub room_id: &'a RoomId,

	/// User whose membership changed.
	///
	/// Both local and remote users are represented in the membership indexes.
	pub user_id: &'a UserId,

	/// Membership event content driving the transition.
	///
	/// The membership state selects which indexes are written and cleared.
	pub membership_event: RoomMemberEventContent,

	/// User who sent the membership event.
	///
	/// The transition records it for trace attribution rather than reading it.
	pub sender: &'a UserId,

	/// Stripped room state associated with an invite or knock.
	///
	/// Other membership transitions leave this value unused. An absent or empty
	/// value preserves an invite's or knock's stored state rather than clearing
	/// it.
	pub last_state: StrippedRoomState,

	/// Servers supplied as routing hints for an invite.
	///
	/// Invite handling stores only non-empty lists. The routing hints commit
	/// with the membership indexes.
	pub invite_via: Option<Vec<OwnedServerName>>,

	/// Event ID of the current invitation.
	///
	/// An absent ID clears any previously recorded ID on an invite transition.
	pub invite_event: Option<&'a EventId>,

	/// Whether to rebuild the room's aggregate membership counts.
	///
	/// Bulk state updates can defer this rebuild until all transitions are
	/// applied.
	pub update_joined_count: bool,

	/// Stream position of the user's own join this event replaces, set only for
	/// a profile change.
	///
	/// Such a join keeps a recorded position no later than the one it replaces,
	/// so it never reads as a fresh join. Any other join records its own
	/// position, as does a profile change over a position a forced replay
	/// recorded after the replaced join.
	pub replaced_join: Option<PduCount>,

	/// Whether a local user's join copies their push rule for the room's
	/// predecessor.
	///
	/// An append sets it for a join that replaces no join of the user, so a
	/// profile change, a replayed transition and an eventless one never copy;
	/// the copy commits with the join's rows.
	pub copy_push_rule: bool,

	/// Stream position associated with the membership event, or `()` from an
	/// append, which prepares its transition before the event takes its count
	/// and gives the count at staging.
	///
	/// Count-indexed membership rows store its unsigned representation.
	pub count: Count,
}

/// A membership transition with its row changes selected.
///
/// [`super::Service::read_copies`] reads the copies it plans, after which staging
/// writes what preparation decided and fails no more, so a write holding a
/// transition holds all of it.
pub(crate) struct Prepared<'a> {
	room_id: &'a RoomId,
	user_id: &'a UserId,
	rows: Rows<'a>,
	copies: Copies<'a>,
	departure: bool,
	update_joined_count: bool,
}

/// The membership rows a transition writes.
///
/// A join that keeps its position is a profile change over a recorded join,
/// which leaves the join's row alone; any other join also marks the user as
/// having joined the room once. The transitions that replace a recorded
/// departure carry how the user's last join ended.
pub(super) enum Rows<'a> {
	Joined(Joined),
	Invited(Invited<'a>),
	Left(Left),
	Knocked(Knocked),
	Unchanged,
}

pub(super) struct Joined {
	pub(super) first: bool,
	keep_position: bool,
}

#[derive(Default)]
pub(super) struct Left {
	state: LeftState,
	ended: JoinEnd,
}

/// The state a departure leaves for its room: an empty event array, or the
/// forgotten marker.
///
/// Either way the departure's position stays for incremental sync.
#[derive(Clone, Copy, Default)]
pub(super) enum LeftState {
	#[default]
	Empty,
	Forgotten,
}

pub(super) struct Invited<'a> {
	state: Vec<u8>,
	event: Option<&'a EventId>,
	via: Option<Vec<u8>>,
	ended: JoinEnd,
}

pub(super) struct Knocked {
	state: Vec<u8>,
	ended: JoinEnd,
}

/// What a staged transition leaves for after its write commits.
///
/// The account data lock its copies took stays held until the membership
/// write commits.
pub(crate) struct Staged<'a> {
	room_id: &'a RoomId,
	user_id: &'a UserId,
	departure: bool,
	update_joined_count: bool,
	updating: Option<Updating>,
}

/// A room's aggregate membership as a write leaves it.
///
/// Its counts include the rows the write stages. Of the joined members'
/// servers, those already recorded are dropped, leaving the servers to add;
/// a recorded server no member is joined from is stale.
struct Aggregate {
	joined: u64,
	invited: u64,
	knocked: u64,
	added: Servers,
	stale: StaleServers,
}

/// Applies one membership transition to the derived cache indexes in one write.
///
/// Remote users are created before their transition is recorded, and paired
/// forward and reverse rows change together. Joins can copy predecessor-room
/// account data and keep the recorded join position across a profile change,
/// while leaves can trigger push-badge refresh and configured forget behavior.
/// Aggregate room counts are rebuilt only when requested by the update
/// descriptor.
///
/// # Errors
///
/// Returns a failed read the transition depends on, with none of its rows
/// written; a remote user's stub may already exist.
#[implement(super::Service)]
pub async fn update_membership(&self, update: MembershipUpdate<'_>) -> Result {
	let count = update.count;
	let prepared = self.prepare_membership(update, None).await?;
	let prepared = self.read_copies(prepared).await;
	let (txn, staged) = self
		.stage_membership(self.services.db.txn(), prepared, count)
		.await;

	txn.execute();

	// A departure drops the room from the account-wide badge total.
	if let Some(departed) = self.finish_membership(staged).await {
		self.services
			.sending
			.refresh_push_badge(departed)
			.await
			.log_err()
			.ok();
	}

	Ok(())
}

impl<'a> MembershipUpdate<'a> {
	/// A transition a user makes to their own membership.
	///
	/// The user is also the sender; the update carries no stripped state or
	/// invite routing, is not a profile change, copies no push rule, and
	/// rebuilds the room's aggregate counts. A caller changes any of these by
	/// struct update.
	#[must_use]
	pub fn self_sent(
		room_id: &'a RoomId,
		user_id: &'a UserId,
		membership_event: RoomMemberEventContent,
		count: PduCount,
	) -> Self {
		Self {
			room_id,
			user_id,
			membership_event,
			sender: user_id,
			last_state: None,
			invite_via: None,
			invite_event: None,
			update_joined_count: true,
			replaced_join: None,
			copy_push_rule: false,
			count,
		}
	}
}

/// The user the transition makes leave the room or bans, if any.
///
/// The user may be remote; the caller decides whether a local badge is owed.
#[implement(Prepared, generics = "<'a>", params = "<'a>")]
#[inline]
pub(crate) fn departed(&self) -> Option<&'a UserId> { self.departure.then_some(self.user_id) }

#[implement(Prepared, generics = "<'a>", params = "<'a>")]
#[inline]
pub(crate) fn user_id(&self) -> &'a UserId { self.user_id }

/// The user the transition names and whether it leaves them joined; none for a
/// transition writing no membership rows.
///
/// A replay reads it for push, which evaluates the event the replay goes with
/// before the transition is staged.
#[implement(Prepared, generics = "<'a>", params = "<'a>")]
pub(crate) fn joins(&self) -> Option<(&'a UserId, bool)> {
	let joins = match self.rows {
		| Rows::Unchanged => return None,
		| Rows::Joined(_) => true,
		| Rows::Invited(_) | Rows::Knocked(_) | Rows::Left(_) => false,
	};

	Some((self.user_id, joins))
}

/// Whether the transition plans copies for [`super::Service::read_copies`] to
/// read.
///
/// A transition planning none stages without taking the user's account data
/// lock.
#[implement(Prepared, generics = "<'a>", params = "<'a>")]
#[inline]
pub(crate) fn plans_copies(&self) -> bool { matches!(self.copies, Copies::Planned(_)) }

/// Reads the account data a prepared join copies, under the user's account data
/// lock.
///
/// The lock is held until the copies' write commits. A transition copying
/// nothing passes through.
#[implement(super::Service)]
pub(crate) async fn read_copies<'a>(&self, prepared: Prepared<'a>) -> Prepared<'a> {
	let Copies::Planned(plan) = prepared.copies else {
		return prepared;
	};

	let copied = self
		.copies(prepared.room_id, prepared.user_id, plan)
		.await;

	Prepared {
		copies: Copies::Read(Box::new(copied)),
		..prepared
	}
}

/// Stages a prepared transition at `count` into a write the caller commits.
///
/// The aggregate scan runs after the membership rows, so the room's counts and
/// servers include the transition. Each copied revision is keyed by `count`.
#[implement(super::Service)]
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		%count,
	),
)]
pub(crate) async fn stage_membership<'a>(
	&self,
	txn: Txn,
	Prepared {
		room_id,
		user_id,
		rows,
		copies,
		departure,
		update_joined_count,
	}: Prepared<'a>,
	count: PduCount,
) -> (Txn, Staged<'a>) {
	debug_assert!(!matches!(copies, Copies::Planned(_)), "copies read before staging");

	let txn = self.stage_rows(txn, room_id, user_id, count, rows);
	let (txn, updating) = match copies {
		| Copies::Read(copied) => self.stage_copies(txn, *copied, count).await,
		| _ => (txn, None),
	};

	let txn = if update_joined_count {
		self.stage_joined_count(txn, room_id).await
	} else {
		txn
	};

	let staged = Staged {
		room_id,
		user_id,
		departure,
		update_joined_count,
		updating,
	};

	(txn, staged)
}

/// Finishes a transition after its write commits, returning a departed local
/// user, whose badge no longer counts the room.
///
/// The account data lock is released and a rebuilt room drops its cached
/// appservice decisions, right after the rebuilt aggregates became visible, as
/// the standalone rebuild does. A departure then updates LiveKit. The caller
/// refreshes the departed user's badge, or has staged it in the write.
#[implement(super::Service)]
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		%room_id,
		%user_id,
	),
)]
pub(crate) async fn finish_membership<'a>(
	&self,
	Staged {
		room_id,
		user_id,
		departure,
		update_joined_count,
		updating,
	}: Staged<'a>,
) -> Option<&'a UserId> {
	drop(updating);

	if update_joined_count {
		self.forget_appservice_answers(room_id);
	}

	if !departure {
		return None;
	}

	#[cfg(feature = "livekit")]
	self.services
		.livekit
		.on_departure(room_id, user_id)
		.await;

	self.services
		.globals
		.user_is_local(user_id)
		.then_some(user_id)
}

/// Rebuilds a room's aggregate membership and server indexes.
///
/// Current join, invite, and knock rows are counted, and participating servers
/// are reconciled in one database transaction. A row that does not decode is
/// left out. The room's appservice membership cache is invalidated after the
/// transaction executes.
///
/// # Errors
///
/// Returns the storage error of a failed read, without writing anything.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip(self))]
pub async fn update_joined_count(&self, room_id: &RoomId) -> Result {
	let (txn, recounted) = self
		.stage_recount(self.services.db.txn(), room_id)
		.await;

	recounted?;
	txn.execute();
	self.forget_appservice_answers(room_id);

	Ok(())
}

/// Rebuilds a room's membership counts and server indexes from a write's view.
///
/// The join, invite and knock rows and the recorded servers are read through
/// the write, so a transition it stages is counted. When the storage engine
/// fails one of those reads, the room keeps its recorded counts and servers
/// until its next membership change, since a short read would drop servers that
/// are still joined.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip(self, txn))]
pub(crate) async fn stage_joined_count(&self, txn: Txn, room_id: &RoomId) -> Txn {
	let (txn, recounted) = self.stage_recount(txn, room_id).await;

	recounted
		.inspect_err(|error| error!(%room_id, %error, "Room member counts not updated."))
		.ok();

	txn
}

/// Stages a room's aggregates as a write leaves them.
///
/// If a read fails, returns the unchanged write and the storage error.
#[implement(super::Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn stage_recount(&self, txn: Txn, room_id: &RoomId) -> (Txn, Result) {
	let joined = self.staged_joined(&txn, room_id);
	let invited = staged_count(&txn, &self.db.roomuserid_invitecount, room_id);
	let knocked = staged_count(&txn, &self.db.roomuserid_knockedcount, room_id);

	// Overlap initial seeks; cursor traversal remains synchronous.
	let ((joined, servers), invited, knocked) = match try_join3(joined, invited, knocked).await {
		| Ok(counted) => counted,
		| Err(error) => return (txn, Err(error)),
	};

	let (added, stale) = match self.server_changes(&txn, room_id, servers).await {
		| Ok(changes) => changes,
		| Err(error) => return (txn, Err(error)),
	};

	let aggregate = Aggregate { joined, invited, knocked, added, stale };

	(self.stage_aggregate(txn, room_id, aggregate), Ok(()))
}

#[implement(super::Service)]
fn staged_joined<'a>(
	&'a self,
	txn: &'a Txn,
	room_id: &'a RoomId,
) -> impl Future<Output = Result<(u64, Servers)>> + Send + 'a {
	let tally = |(count, mut servers): (u64, Servers), joined: &UserId| {
		let server = joined.server_name();

		if !servers.contains(server) {
			servers.insert(server.to_owned());
		}

		Ok((count.saturating_add(1), servers))
	};

	staged_members(txn, &self.db.roomuserid_joinedcount, room_id)
		.ready_try_fold((0_u64, Servers::new()), tally)
}

fn staged_count<'a>(
	txn: &'a Txn,
	map: &'a Arc<Map>,
	room_id: &'a RoomId,
) -> impl Future<Output = Result<u64>> + Send + 'a {
	staged_members(txn, map, room_id)
		.ready_try_fold(0_u64, |count, _| Ok(count.saturating_add(1)))
}

/// Streams the users a membership index holds for a room, read through a
/// write.
///
/// A row that does not decode is left out, and a failed read is yielded. Each
/// user ID borrows the cursor, so a caller consumes or owns it before the
/// stream advances.
fn staged_members<'a>(
	txn: &'a Txn,
	map: &'a Arc<Map>,
	room_id: &'a RoomId,
) -> impl Stream<Item = Result<&'a UserId>> + Send + 'a {
	txn.keys_prefix(map, &(room_id, Interfix))
		.ignore_undecodable()
		.map_ok(|(_, user_id): (Ignore, &UserId)| user_id)
}

/// Splits a room's joined servers against the servers recorded for it, read
/// through a write.
///
/// A joined server already recorded drops out, leaving the servers to add; a
/// recorded server no member is joined from is stale. A failed read of the
/// recorded servers gives neither.
#[implement(super::Service)]
fn server_changes<'a>(
	&'a self,
	txn: &'a Txn,
	room_id: &'a RoomId,
	servers: Servers,
) -> impl Future<Output = Result<(Servers, StaleServers)>> + Send + 'a {
	let split = |(mut added, mut stale): (Servers, StaleServers),
	             (_, server): (Ignore, &ServerName)| {
		if !added.remove(server) {
			stale.push(server.to_owned());
		}

		Ok((added, stale))
	};

	txn.keys_prefix(&self.db.roomserverids, &(room_id, Interfix))
		.ignore_undecodable()
		.ready_try_fold((servers, StaleServers::new()), split)
}

#[implement(super::Service)]
fn stage_aggregate(
	&self,
	txn: Txn,
	room_id: &RoomId,
	Aggregate { joined, invited, knocked, added, stale }: Aggregate,
) -> Txn {
	let counts = [
		(&self.db.roomid_joinedcount, joined),
		(&self.db.roomid_invitedcount, invited),
		(&self.db.roomid_knockedcount, knocked),
	];

	let txn = counts
		.into_iter()
		.fold(txn, |mut txn, (map, count)| {
			txn.insert_raw(map, room_id, count.to_be_bytes());
			txn
		});

	let txn = stale.into_iter().fold(txn, |mut txn, server| {
		txn.del(&self.db.roomserverids, (room_id, &server));
		txn.del(&self.db.serverroomids, (&server, room_id));
		txn
	});

	added.into_iter().fold(txn, |mut txn, server| {
		txn.put_raw(&self.db.roomserverids, (room_id, &server), []);
		txn.put_raw(&self.db.serverroomids, (&server, room_id), []);
		txn
	})
}

/// Drops the room's cached appservice answers, once a write rebuilding its
/// aggregates has committed.
///
/// Dropped before the commit, they could be cached again from the old
/// membership by a reader in between.
#[implement(super::Service)]
pub(crate) fn forget_appservice_answers(&self, room_id: &RoomId) {
	self.appservice_in_room_cache
		.write()
		.expect("locked")
		.invalidated()
		.remove(room_id);
}

/// Writes the paired indexes for a current join transition.
///
/// Invite, leave, and knock rows for the same user and room are removed in the
/// same transaction, which also marks the user as having joined once. This
/// low-level helper skips the predecessor copying and aggregate rebuilding
/// performed by [`super::Service::update_membership`].
#[implement(super::Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub(crate) fn mark_as_joined(&self, user_id: &UserId, room_id: &RoomId, count: PduCount) {
	let joined = Joined { first: false, keep_position: false };
	let mut txn = self.services.db.txn();

	self.stage_join(&mut txn, user_id, room_id, count, joined);
	txn.execute();
}

/// Writes the paired indexes for a current leave transition.
///
/// The leave state starts as an empty event array, and join, invite, and knock
/// rows are removed in the same transaction. This low-level helper skips the
/// leave policy, the record of an earlier departure, and the aggregate
/// rebuilding performed by [`super::Service::update_membership`].
#[implement(super::Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub(crate) fn mark_as_left(&self, user_id: &UserId, room_id: &RoomId, count: PduCount) {
	let mut txn = self.services.db.txn();

	self.stage_left(&mut txn, user_id, room_id, count, Left::default());
	txn.execute();
}

#[implement(super::Service)]
fn stage_rows(
	&self,
	mut txn: Txn,
	room_id: &RoomId,
	user_id: &UserId,
	count: PduCount,
	rows: Rows<'_>,
) -> Txn {
	match rows {
		| Rows::Unchanged => {},
		| Rows::Joined(joined) => self.stage_join(&mut txn, user_id, room_id, count, joined),
		| Rows::Invited(invited) =>
			self.stage_invited(&mut txn, user_id, room_id, count, invited),
		| Rows::Knocked(knocked) =>
			self.stage_knocked(&mut txn, user_id, room_id, count, &knocked),
		| Rows::Left(left) => self.stage_left(&mut txn, user_id, room_id, count, left),
	}

	txn
}

/// Queues a join's rows.
///
/// A profile change that keeps the recorded join position leaves the joined
/// rows as they are; any other join writes them at its own position. It also
/// marks the user as having joined the room once, which drops the recorded end
/// of an earlier join.
#[implement(super::Service)]
fn stage_join(
	&self,
	txn: &mut Txn,
	user_id: &UserId,
	room_id: &RoomId,
	count: PduCount,
	Joined { first, keep_position }: Joined,
) {
	if keep_position && !first {
		return;
	}

	let (userroom_id, roomuser_id) = membership_keys(user_id, room_id);

	txn.insert_raw(&self.db.roomuseroncejoinedids, &userroom_id, []);

	if !keep_position {
		self.stage_joined(txn, &userroom_id, &roomuser_id, count);
	}
}

/// Queues a current invite's paired indexes, removing the user's other
/// membership rows for the room.
///
/// The room's merged routing hints, when the invite carried any, commit with
/// them.
#[implement(super::Service)]
fn stage_invited(
	&self,
	txn: &mut Txn,
	user_id: &UserId,
	room_id: &RoomId,
	count: PduCount,
	Invited { state, event, via, ended }: Invited<'_>,
) {
	let (userroom_id, roomuser_id) = membership_keys(user_id, room_id);

	self.stage_join_end(txn, &userroom_id, count, ended);
	txn.insert_raw(&self.db.userroomid_invitestate, &userroom_id, state);
	txn.raw_put(&self.db.roomuserid_invitecount, &roomuser_id, (count.into_unsigned(), event));
	txn.del_raw(&self.db.userroomid_joinedcount, &userroom_id);
	txn.del_raw(&self.db.roomuserid_joinedcount, &roomuser_id);
	txn.del_raw(&self.db.userroomid_leftstate, &userroom_id);
	txn.del_raw(&self.db.roomuserid_leftcount, &roomuser_id);
	txn.del_raw(&self.db.userroomid_knockedstate, &userroom_id);
	txn.del_raw(&self.db.roomuserid_knockedcount, &roomuser_id);

	if let Some(via) = via {
		txn.insert_raw(&self.db.roomid_inviteviaservers, room_id.as_bytes(), via);
	}
}

/// Returns the user-room key, then the room-user key, of a user's membership
/// in a room.
///
/// Each membership kind is indexed both ways, by user for the user's rooms and
/// by room for its members, so every transition writes or clears both rows.
fn membership_keys(user_id: &UserId, room_id: &RoomId) -> (KeyBuf, KeyBuf) {
	let userroom_id = serialize_key((user_id, room_id)).expect("failed to serialize userroom_id");
	let roomuser_id = serialize_key((room_id, user_id)).expect("failed to serialize roomuser_id");

	(userroom_id, roomuser_id)
}

/// Keeps where the user's last join ended when a transition replaces the
/// departure that ended it.
///
/// A departure replayed at its own position replaces nothing. Writing an end
/// that is already kept changes nothing.
#[implement(super::Service)]
fn stage_join_end(&self, txn: &mut Txn, userroom_id: &[u8], count: PduCount, ended: JoinEnd) {
	let ends = &self.db.roomuseroncejoinedids;

	match ended {
		| JoinEnd::Forgotten => txn.insert_raw(ends, userroom_id, FORGOTTEN_JOIN),
		| JoinEnd::Departed(ended) if ended < count.into_unsigned() =>
			txn.insert_raw(ends, userroom_id, ended.to_be_bytes()),
		| JoinEnd::Departed(_) | JoinEnd::Absent => {},
	}
}

#[implement(super::Service)]
fn stage_knocked(
	&self,
	txn: &mut Txn,
	user_id: &UserId,
	room_id: &RoomId,
	count: PduCount,
	Knocked { state, ended }: &Knocked,
) {
	let (userroom_id, roomuser_id) = membership_keys(user_id, room_id);

	self.stage_join_end(txn, &userroom_id, count, *ended);

	let count = count.into_unsigned().to_be_bytes();

	txn.insert_raw(&self.db.userroomid_knockedstate, &userroom_id, state);
	txn.insert_raw(&self.db.roomuserid_knockedcount, &roomuser_id, count);
	txn.del_raw(&self.db.userroomid_joinedcount, &userroom_id);
	txn.del_raw(&self.db.roomuserid_joinedcount, &roomuser_id);
	txn.del_raw(&self.db.userroomid_invitestate, &userroom_id);
	txn.del_raw(&self.db.roomuserid_invitecount, &roomuser_id);
	txn.del_raw(&self.db.userroomid_leftstate, &userroom_id);
	txn.del_raw(&self.db.roomuserid_leftcount, &roomuser_id);
}

/// Queues a current leave's paired indexes, removing the user's other
/// membership rows for the room.
///
/// The departure's position stays for incremental sync whichever state it
/// leaves.
#[implement(super::Service)]
fn stage_left(
	&self,
	txn: &mut Txn,
	user_id: &UserId,
	room_id: &RoomId,
	count: PduCount,
	Left { state, ended }: Left,
) {
	let (userroom_id, roomuser_id) = membership_keys(user_id, room_id);

	self.stage_join_end(txn, &userroom_id, count, ended);

	let count = count.into_unsigned().to_be_bytes();
	let state = match state {
		| LeftState::Empty => EMPTY_LEFT_STATE,
		| LeftState::Forgotten => FORGOTTEN_STATE,
	};

	txn.insert_raw(&self.db.userroomid_leftstate, &userroom_id, state);
	txn.insert_raw(&self.db.roomuserid_leftcount, &roomuser_id, count);
	txn.del_raw(&self.db.userroomid_joinedcount, &userroom_id);
	txn.del_raw(&self.db.roomuserid_joinedcount, &roomuser_id);
	txn.del_raw(&self.db.userroomid_invitestate, &userroom_id);
	txn.del_raw(&self.db.roomuserid_invitecount, &roomuser_id);
	txn.del_raw(&self.db.userroomid_knockedstate, &userroom_id);
	txn.del_raw(&self.db.roomuserid_knockedcount, &roomuser_id);
}

#[implement(super::Service)]
fn stage_joined(&self, txn: &mut Txn, userroom_id: &[u8], roomuser_id: &[u8], count: PduCount) {
	let count = count.into_unsigned().to_be_bytes();

	txn.insert_raw(&self.db.userroomid_joinedcount, userroom_id, count);
	txn.insert_raw(&self.db.roomuserid_joinedcount, roomuser_id, count);
	txn.del_raw(&self.db.userroomid_invitestate, userroom_id);
	txn.del_raw(&self.db.roomuserid_invitecount, roomuser_id);
	txn.del_raw(&self.db.userroomid_leftstate, userroom_id);
	txn.del_raw(&self.db.roomuserid_leftcount, roomuser_id);
	txn.del_raw(&self.db.userroomid_knockedstate, userroom_id);
	txn.del_raw(&self.db.roomuserid_knockedcount, roomuser_id);
}

/// Forgets a user's retained leave state for a room.
///
/// The state value becomes a tombstone while its departure position remains
/// available to incremental sync. Callers hold the room state lock so a rejoin
/// cannot race this write; a room without a recorded departure stays absent.
#[implement(super::Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub async fn forget(&self, room_id: &RoomId, user_id: &UserId) -> Result {
	let userroom_id = (user_id, room_id);

	if self
		.get_departure_count(room_id, user_id)
		.await
		.optional()?
		.is_none()
	{
		self.db.userroomid_leftstate.del(userroom_id);

		return Ok(());
	}

	self.db
		.userroomid_leftstate
		.put_raw(userroom_id, FORGOTTEN_STATE);

	Ok(())
}

/// Length floor for an invite whose stripped state holds no events.
///
/// The invite writer encodes an empty state as exactly these bytes, and
/// `has_invite_state` relies on that encoding: a longer row carries at least
/// one event. A change to the value codec moves the floor.
pub(super) const EMPTY_INVITE_STATE: &[u8] = b"[]";

/// A departure's empty left state, an event array as the value codec writes it.
///
/// Readers decode these bytes as an empty event array, as they did the
/// serialized empty vector this constant replaces.
const EMPTY_LEFT_STATE: &[u8] = b"[]";
