//! Membership-transition writes for the state cache.
//!
//! Each transition updates paired membership indexes and removes incompatible
//! prior states in one database transaction. Optional aggregate rebuilding
//! refreshes room counts, server participation, and appservice decisions after
//! the per-user transition lands.

use std::{collections::HashSet, sync::Arc};

use futures::{
	FutureExt, StreamExt,
	future::{join, join3},
};
use ruma::{
	EventId, OwnedServerName, RoomId, UserId,
	events::{
		AnyStrippedStateEvent, AnySyncStateEvent, GlobalAccountDataEventType,
		RoomAccountDataEventType, StateEventType,
		direct::DirectEvent,
		room::{
			create::RoomCreateEventContent,
			member::{MembershipState, RoomMemberEventContent},
		},
	},
	serde::Raw,
};
use tuwunel_core::{
	Result, at, implement, is_equal_to, is_not_empty,
	utils::{
		BoolExt, FutureBoolExt, OptionExt, ReadyExt,
		future::ReadyBoolExt,
		result::{LogErr, NotFound},
	},
	warn,
};
use tuwunel_database::{Json, Map, Txn, keyval::ValBuf, serialize_key, serialize_val};
use tuwunel_matrix::PduCount;

use super::FORGOTTEN_STATE;

/// Optional stripped room state attached to invite and knock transitions.
///
/// `None` means the caller supplied no state, while `Some` can contain an empty
/// event vector. Invite and knock handling preserve an existing nonempty row
/// when no new state is supplied.
pub type StrippedRoomState = Option<Vec<Raw<AnyStrippedStateEvent>>>;

struct Invite<'a> {
	last_state: StrippedRoomState,
	invite_via: Option<Vec<OwnedServerName>>,
	invite_event: Option<&'a EventId>,
}

/// Parameters for one membership cache transition.
///
/// Borrowed identifiers remain valid only for the duration of the update. Owned
/// event data is consumed by the selected transition.
pub struct MembershipUpdate<'a> {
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

	/// Stream position associated with the membership event.
	///
	/// Count-indexed membership rows store its unsigned representation.
	pub count: PduCount,
}

/// Applies one membership transition to the derived cache indexes.
///
/// Remote users are created before their transition is recorded, and paired
/// forward and reverse rows change together. Joins can copy predecessor-room
/// account data and keep the recorded join position across a profile change,
/// while leaves can trigger push-badge refresh and configured forget behavior.
/// Aggregate room counts are rebuilt only when requested by the update
/// descriptor.
#[implement(super::Service)]
#[tracing::instrument(
		level = "debug",
		skip_all,
		fields(
			%room_id,
			%user_id,
			%sender,
			%count,
			?membership_event,
		),
	)]
pub async fn update_membership(
	&self,
	MembershipUpdate {
		room_id,
		user_id,
		membership_event,
		sender,
		last_state,
		invite_via,
		invite_event,
		update_joined_count,
		replaced_join,
		count,
	}: MembershipUpdate<'_>,
) -> Result {
	let membership = membership_event.membership;

	self.ensure_remote_user(user_id).await?;

	match membership {
		| MembershipState::Join => {
			self.handle_join(room_id, user_id, count, replaced_join)
				.await?;
		},
		| MembershipState::Invite => {
			// An ignored sender's invite is stored anyway; the recipient's list
			// is applied when it is served, by InviteFilter::permission.
			let invite = Invite { last_state, invite_via, invite_event };

			self.mark_as_invited(user_id, room_id, count, invite)
				.await?;
		},
		| MembershipState::Leave | MembershipState::Ban => {
			self.handle_leave(room_id, user_id, count).await?;

			#[cfg(feature = "livekit")]
			self.services
				.livekit
				.on_departure(room_id, user_id)
				.await;

			// A departure drops the room from the account-wide badge total.
			if self.services.globals.user_is_local(user_id) {
				self.services
					.sending
					.refresh_push_badge(user_id)
					.await
					.log_err()
					.ok();
			}
		},
		| MembershipState::Knock => {
			self.mark_as_knocked(user_id, room_id, count, last_state)
				.await?;
		},
		| _ => {},
	}

	if update_joined_count {
		self.update_joined_count(room_id).await;
	}

	Ok(())
}

impl<'a> MembershipUpdate<'a> {
	/// A transition a user makes to their own membership.
	///
	/// The user is also the sender; the update carries no stripped state or
	/// invite routing, is not a profile change, and rebuilds the room's aggregate
	/// counts. A caller changes any of these by struct update.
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
			count,
		}
	}
}

/// Rebuilds a room's aggregate membership and server indexes.
///
/// Current join, invite, and knock rows are counted, and participating servers
/// are reconciled in one database transaction. Source-stream errors are
/// skipped, and the room's appservice membership cache is invalidated after
/// the transaction executes.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip(self))]
pub async fn update_joined_count(&self, room_id: &RoomId) {
	let joined = self.joined_count(room_id);
	let invited = self.room_members_invited(room_id).count();
	let knocked = self.room_members_knocked(room_id).count();
	// Overlap initial seeks; cursor traversal remains synchronous.
	let ((joinedcount, joined_servers), invitedcount, knockedcount) =
		join3(joined, invited, knocked).await;

	let invitedcount = u64::try_from(invitedcount).unwrap_or(0);
	let knockedcount = u64::try_from(knockedcount).unwrap_or(0);
	let txn = Txn::insert_each_slice(&[
		(&self.db.roomid_joinedcount, room_id, joinedcount.to_be_bytes()),
		(&self.db.roomid_invitedcount, room_id, invitedcount.to_be_bytes()),
		(&self.db.roomid_knockedcount, room_id, knockedcount.to_be_bytes()),
	]);

	let (txn, joined_servers) = self
		.room_servers(room_id)
		.ready_fold((txn, joined_servers), |(mut txn, mut servers), old_server| {
			if !servers.remove(old_server) {
				txn.del(&self.db.roomserverids, (room_id, old_server));
				txn.del(&self.db.serverroomids, (old_server, room_id));
			}

			(txn, servers)
		})
		.await;

	joined_servers
		.iter()
		.fold(txn, |mut txn, server| {
			let roomserver_id =
				serialize_key((room_id, server)).expect("failed to serialize roomserver_id");

			let serverroom_id =
				serialize_key((server, room_id)).expect("failed to serialize serverroom_id");

			txn.insert_raw(&self.db.roomserverids, roomserver_id, []);
			txn.insert_raw(&self.db.serverroomids, serverroom_id, []);
			txn
		})
		.execute();

	self.appservice_in_room_cache
		.write()
		.expect("locked")
		.invalidated()
		.remove(room_id);
}

#[implement(super::Service)]
fn joined_count<'a>(
	&'a self,
	room_id: &'a RoomId,
) -> impl Future<Output = (u64, HashSet<OwnedServerName>)> + Send + 'a {
	self.room_members(room_id).ready_fold(
		(0_u64, HashSet::new()),
		|(count, mut servers), joined| {
			servers.insert(joined.server_name().to_owned());
			(count.saturating_add(1), servers)
		},
	)
}

/// Writes the paired indexes for a current join transition.
///
/// Invite, leave, and knock rows for the same user and room are removed in the
/// same transaction. This low-level helper skips once-joined bookkeeping,
/// predecessor copying, and aggregate rebuilding performed by
/// [`super::Service::update_membership`].
#[implement(super::Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub(crate) fn mark_as_joined(&self, user_id: &UserId, room_id: &RoomId, count: PduCount) {
	let userroom_id = (user_id, room_id);
	let userroom_id = serialize_key(userroom_id).expect("failed to serialize userroom_id");

	let roomuser_id = (room_id, user_id);
	let roomuser_id = serialize_key(roomuser_id).expect("failed to serialize roomuser_id");

	let count = count.into_unsigned().to_be_bytes();
	let mut txn = self.services.db.txn();

	txn.insert_raw(&self.db.userroomid_joinedcount, &userroom_id, count);
	txn.insert_raw(&self.db.roomuserid_joinedcount, &roomuser_id, count);
	txn.del_raw(&self.db.userroomid_invitestate, &userroom_id);
	txn.del_raw(&self.db.roomuserid_invitecount, &roomuser_id);
	txn.del_raw(&self.db.userroomid_leftstate, &userroom_id);
	txn.del_raw(&self.db.roomuserid_leftcount, &roomuser_id);
	txn.del_raw(&self.db.userroomid_knockedstate, &userroom_id);
	txn.del_raw(&self.db.roomuserid_knockedcount, &roomuser_id);
	txn.execute();
}

/// Writes the paired indexes for a current leave transition.
///
/// The leave state starts as an empty event array, and join, invite, and knock
/// rows are removed in the same transaction. This low-level helper skips leave
/// policy and aggregate rebuilding performed by
/// [`super::Service::update_membership`].
#[implement(super::Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub(crate) fn mark_as_left(&self, user_id: &UserId, room_id: &RoomId, count: PduCount) {
	let userroom_id = (user_id, room_id);
	let userroom_id = serialize_key(userroom_id).expect("failed to serialize userroom_id");

	let roomuser_id = (room_id, user_id);
	let roomuser_id = serialize_key(roomuser_id).expect("failed to serialize roomuser_id");

	let leftstate = serialize_val(Json(Vec::<Raw<AnySyncStateEvent>>::new()))
		.expect("failed to serialize left state");

	let count = count.into_unsigned().to_be_bytes();
	let mut txn = self.services.db.txn();

	txn.insert_raw(&self.db.userroomid_leftstate, &userroom_id, leftstate);
	txn.insert_raw(&self.db.roomuserid_leftcount, &roomuser_id, count);
	txn.del_raw(&self.db.userroomid_joinedcount, &userroom_id);
	txn.del_raw(&self.db.roomuserid_joinedcount, &roomuser_id);
	txn.del_raw(&self.db.userroomid_invitestate, &userroom_id);
	txn.del_raw(&self.db.roomuserid_invitecount, &roomuser_id);
	txn.del_raw(&self.db.userroomid_knockedstate, &userroom_id);
	txn.del_raw(&self.db.roomuserid_knockedcount, &roomuser_id);
	txn.execute();
}

/// Writes the paired indexes for a current knock transition.
///
/// Missing or empty stripped state preserves an existing nonempty knock row,
/// while a new state replaces it. Join, invite, and leave rows are removed in
/// the same transaction, and aggregate rebuilding is left to
/// [`super::Service::update_membership`].
#[implement(super::Service)]
#[tracing::instrument(skip(self, knocked_state), level = "debug")]
pub(crate) async fn mark_as_knocked(
	&self,
	user_id: &UserId,
	room_id: &RoomId,
	count: PduCount,
	knocked_state: StrippedRoomState,
) -> Result {
	let userroom_id = (user_id, room_id);
	let userroom_id = serialize_key(userroom_id).expect("failed to serialize userroom_id");

	let roomuser_id = (room_id, user_id);
	let roomuser_id = serialize_key(roomuser_id).expect("failed to serialize roomuser_id");

	let knocked_state = self
		.stripped_state_row(&self.db.userroomid_knockedstate, &userroom_id, knocked_state)
		.await?;

	let count = count.into_unsigned().to_be_bytes();
	let mut txn = self.services.db.txn();

	txn.insert_raw(&self.db.userroomid_knockedstate, &userroom_id, knocked_state);
	txn.insert_raw(&self.db.roomuserid_knockedcount, &roomuser_id, count);
	txn.del_raw(&self.db.userroomid_joinedcount, &userroom_id);
	txn.del_raw(&self.db.roomuserid_joinedcount, &roomuser_id);
	txn.del_raw(&self.db.userroomid_invitestate, &userroom_id);
	txn.del_raw(&self.db.roomuserid_invitecount, &roomuser_id);
	txn.del_raw(&self.db.userroomid_leftstate, &userroom_id);
	txn.del_raw(&self.db.roomuserid_leftcount, &roomuser_id);
	txn.execute();

	Ok(())
}

/// The stripped state a membership row stores.
///
/// A replay carrying no stripped state must not blank a row that has some, so
/// missing or empty state keeps the row's stored value. A probe that fails to
/// read the row is an error, not an absence.
#[implement(super::Service)]
async fn stripped_state_row(
	&self,
	states: &Arc<Map>,
	userroom_id: &[u8],
	last_state: StrippedRoomState,
) -> Result<ValBuf> {
	let last_state = last_state.filter(is_not_empty!());
	let stored = last_state
		.is_none()
		.then_async(|| states.get(userroom_id))
		.await
		.transpose()
		.optional()?
		.flatten();

	let state = stored
		.as_deref()
		.map(ValBuf::from_slice)
		.unwrap_or_else(|| {
			serialize_val(Json(last_state.unwrap_or_default()))
				.expect("failed to serialize stripped state")
		});

	Ok(state)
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

#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip(self))]
fn mark_as_once_joined(&self, user_id: &UserId, room_id: &RoomId) {
	let key = (user_id, room_id);
	let key = serialize_key(key).expect("failed to serialize roomuseroncejoinedid");
	let mut txn = self.services.db.txn();

	txn.insert_raw(&self.db.roomuseroncejoinedids, key, []);
	txn.execute();
}

/// Length floor for an invite whose stripped state holds no events.
///
/// `mark_as_invited` below stores the state as JSON, so a row longer than the
/// empty array carries at least one event. `has_invite_state` probes against
/// this length, so a change to the value codec here moves that floor.
pub(super) const EMPTY_INVITE_STATE: &[u8] = b"[]";

/// Writes the paired indexes for a current invite transition.
///
/// Missing or empty stripped state preserves an existing nonempty invite row,
/// while a new state replaces it. Nonempty routing hints are merged into the
/// room's aggregate hint row and committed with the membership indexes; other
/// membership rows are removed in the same transaction.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip(self, last_state, invite_via))]
async fn mark_as_invited(
	&self,
	user_id: &UserId,
	room_id: &RoomId,
	count: PduCount,
	Invite { last_state, invite_via, invite_event }: Invite<'_>,
) -> Result {
	let userroom_id = (user_id, room_id);
	let userroom_id = serialize_key(userroom_id).expect("failed to serialize userroom_id");

	let roomuser_id = (room_id, user_id);
	let roomuser_id = serialize_key(roomuser_id).expect("failed to serialize roomuser_id");

	// A blanked row would lose the sender the read side judges the invite by.
	let invite_state = self
		.stripped_state_row(&self.db.userroomid_invitestate, &userroom_id, last_state)
		.await?;

	let mut txn = self.services.db.txn();

	txn.insert_raw(&self.db.userroomid_invitestate, &userroom_id, invite_state);
	txn.put(
		&self.db.roomuserid_invitecount,
		(room_id, user_id),
		(count.into_unsigned(), invite_event),
	);

	txn.del_raw(&self.db.userroomid_joinedcount, &userroom_id);
	txn.del_raw(&self.db.roomuserid_joinedcount, &roomuser_id);
	txn.del_raw(&self.db.userroomid_leftstate, &userroom_id);
	txn.del_raw(&self.db.roomuserid_leftcount, &roomuser_id);
	txn.del_raw(&self.db.userroomid_knockedstate, &userroom_id);
	txn.del_raw(&self.db.roomuserid_knockedcount, &roomuser_id);

	if let Some(servers) = invite_via.filter(is_not_empty!()) {
		self.add_servers_invite_via(&mut txn, room_id, servers)
			.await;
	}

	txn.execute();

	Ok(())
}

#[implement(super::Service)]
#[tracing::instrument(skip(self), level = "debug")]
async fn ensure_remote_user(&self, user_id: &UserId) -> Result {
	if self.services.globals.user_is_local(user_id) || self.services.users.exists(user_id).await {
		return Ok(());
	}

	self.services
		.users
		.create(user_id, None, None)
		.await
}

#[implement(super::Service)]
async fn handle_join(
	&self,
	room_id: &RoomId,
	user_id: &UserId,
	count: PduCount,
	replaced_join: Option<PduCount>,
) -> Result {
	if !self.once_joined(user_id, room_id).await {
		self.mark_as_once_joined(user_id, room_id);
		self.copy_predecessor_data(room_id, user_id)
			.await?;
	}

	// A missing, malformed or legacy empty row (read as zero) takes the position.
	let keep = replaced_join
		.map_async(async |replaced| {
			let replaced = replaced.into_normal().into_unsigned();

			self.get_joined_count(room_id, user_id)
				.await
				.is_ok_and(|recorded| (1..=replaced).contains(&recorded))
		})
		.await
		.unwrap_or_default();

	if !keep {
		self.mark_as_joined(user_id, room_id, count);
	}

	Ok(())
}

#[implement(super::Service)]
async fn copy_predecessor_data(&self, room_id: &RoomId, user_id: &UserId) -> Result {
	let Ok(Some(predecessor)) = self
		.services
		.state_accessor
		.room_state_get_content(room_id, &StateEventType::RoomCreate, "")
		.await
		.map(|content: RoomCreateEventContent| content.predecessor)
	else {
		return Ok(());
	};

	join(
		self.copy_predecessor_tags(room_id, user_id, &predecessor.room_id),
		self.copy_predecessor_direct(room_id, user_id, &predecessor.room_id),
	)
	.map(at!(1))
	.await
}

#[implement(super::Service)]
#[tracing::instrument(skip(self), level = "debug")]
async fn copy_predecessor_tags(&self, room_id: &RoomId, user_id: &UserId, predecessor: &RoomId) {
	let Ok(tag_event) = self
		.services
		.account_data
		.get_room(predecessor, user_id, RoomAccountDataEventType::Tag)
		.await
	else {
		return;
	};

	self.services
		.account_data
		.update(Some(room_id), user_id, RoomAccountDataEventType::Tag, &tag_event)
		.await
		.ok();
}

#[implement(super::Service)]
#[tracing::instrument(skip(self), level = "debug")]
async fn copy_predecessor_direct(
	&self,
	room_id: &RoomId,
	user_id: &UserId,
	predecessor: &RoomId,
) -> Result {
	let event_type = GlobalAccountDataEventType::Direct
		.to_string()
		.into();

	self.services
		.account_data
		.modify(None, user_id, event_type, |event: Result<Option<DirectEvent>>| {
			let event = event
				.inspect_err(|error| warn!(%error, "Unreadable m.direct, new room not added"))
				.ok()
				.flatten()
				.and_then(|event| with_successor(event, predecessor, room_id));

			Ok(event)
		})
		.await
}

/// The mapping with the room beside its predecessor, absent when no list names the predecessor.
///
/// Every counterparty list naming the predecessor gains the room and keeps the
/// predecessor, so either room still reads as direct.
fn with_successor(
	mut event: DirectEvent,
	predecessor: &RoomId,
	room_id: &RoomId,
) -> Option<DirectEvent> {
	let listed = event
		.content
		.values_mut()
		.filter(|room_ids| room_ids.iter().any(is_equal_to!(predecessor)))
		.fold(false, |_, room_ids| {
			room_ids.push(room_id.to_owned());
			true
		});

	listed.then_some(event)
}

#[implement(super::Service)]
#[tracing::instrument(skip(self), level = "debug")]
async fn handle_leave(&self, room_id: &RoomId, user_id: &UserId, count: PduCount) -> Result {
	if self.is_forgotten(user_id, room_id).await? {
		return Ok(());
	}

	self.mark_as_left(user_id, room_id, count);

	if !self.services.globals.user_is_local(user_id) {
		return Ok(());
	}

	if self
		.services
		.config
		.rooms
		.forget_forced_upon_leave
		.is_false()
	{
		let not_disabled = self
			.services
			.metadata
			.is_disabled(room_id)
			.is_false();

		let not_banned = self
			.services
			.metadata
			.is_banned(room_id)
			.is_false();

		if not_disabled.and(not_banned).await {
			return Ok(());
		}
	}

	self.forget(room_id, user_id).await
}
