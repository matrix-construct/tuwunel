//! Reads a membership transition's inputs before its write.
//!
//! A join also plans the account data it copies from the room's predecessor.
//! If preparation returns an error, the caller has staged no membership rows.

use std::sync::Arc;

use futures::{
	FutureExt, TryFutureExt,
	future::{join, try_join, try_join3},
};
use ruma::{OwnedEventId, RoomId, UserId, events::room::member::MembershipState};
use tuwunel_core::{
	Result, implement, is_not_empty,
	utils::{BoolExt, FutureBoolExt, OptionExt, future::ReadyBoolExt, result::NotFound},
};
use tuwunel_database::{Json, Map, serialize_to_vec};
use tuwunel_matrix::{PduCount, room::state::resolution::StateMap};

use super::{
	Invite, Invited, Joined, Knocked, Left, LeftState, MembershipUpdate, Prepared, Rows,
	StrippedRoomState,
};
use crate::rooms::state_cache::{JoinEnd, copies::Planning};

/// Prepares a transition's membership rows and plans the predecessor account
/// data a join copies.
///
/// A remote user's stub is created here, ahead of the write. The copies are
/// only planned; [`super::super::Service::read_copies`] reads them under the
/// user's lock. The update's count is not read: staging takes it. A join's
/// predecessor is read from the create event in `at`, else in the room's
/// current state.
///
/// # Errors
///
/// Returns a failure to create a remote user, to read a stored invite or knock
/// state, or to read whether a departed user forgot the room or where a local
/// user's last join ended.
#[implement(super::super::Service)]
#[tracing::instrument(
		level = "debug",
		skip_all,
		fields(
			%room_id,
			%user_id,
			%sender,
			?membership_event,
		),
	)]
pub(crate) async fn prepare_membership<'a, Count>(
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
		copy_push_rule,
		..
	}: MembershipUpdate<'a, Count>,
	at: Option<&StateMap<OwnedEventId>>,
) -> Result<Prepared<'a>> {
	let membership = membership_event.membership;

	self.ensure_remote_user(user_id).await?;

	let rows = match membership {
		| MembershipState::Join =>
			self.prepare_join(room_id, user_id, replaced_join)
				.await,
		| MembershipState::Leave | MembershipState::Ban =>
			self.prepare_leave(room_id, user_id).await?,
		| MembershipState::Knock =>
			self.prepare_knock(user_id, room_id, last_state)
				.await?,
		| MembershipState::Invite => {
			// An ignored sender's invite is stored anyway; the recipient's list
			// is applied when it is served, by InviteFilter::permission.
			let invite = Invite { last_state, invite_via, invite_event };

			self.prepare_invite(user_id, room_id, invite)
				.await?
		},
		| _ => Rows::Unchanged,
	};

	let planning = Planning {
		room_id,
		user_id,
		rows: &rows,
		push_rule: copy_push_rule,
		at,
	};

	let copies = self.plan_copies(planning).await;

	Ok(Prepared {
		room_id,
		user_id,
		rows,
		copies,
		departure: matches!(membership, MembershipState::Leave | MembershipState::Ban),
		update_joined_count,
	})
}

#[implement(super::super::Service)]
#[tracing::instrument(skip(self), level = "debug")]
async fn ensure_remote_user(&self, user_id: &UserId) -> Result {
	if self.services.globals.user_is_local(user_id) {
		return Ok(());
	}

	self.services
		.users
		.create_if_absent(user_id, None, None)
		.await
}

/// Reads whether a join is the user's first in the room, and whether it keeps
/// the recorded join position.
///
/// A profile change keeps the recorded position if the read succeeds and the
/// value lies between one and the replaced join's position, inclusive.
/// Otherwise the join records its new position.
#[implement(super::super::Service)]
async fn prepare_join(
	&self,
	room_id: &RoomId,
	user_id: &UserId,
	replaced_join: Option<PduCount>,
) -> Rows<'static> {
	let first = self.once_joined(user_id, room_id).is_false();

	let keep_position = replaced_join.map_async(async |replaced| {
		let replaced = replaced.into_normal().into_unsigned();

		self.get_joined_count(room_id, user_id)
			.await
			.is_ok_and(|recorded| (1..=replaced).contains(&recorded))
	});

	let (first, keep_position) = join(first, keep_position).await;

	Rows::Joined(Joined {
		first,
		keep_position: keep_position.unwrap_or_default(),
	})
}

/// Reads whether a departure is recorded, and whether it forgets the room.
///
/// A room the user already forgot records nothing more. A local user forgets a
/// room on leaving when configured to, or when the room is disabled or banned.
#[implement(super::super::Service)]
async fn prepare_leave(&self, room_id: &RoomId, user_id: &UserId) -> Result<Rows<'static>> {
	if self.is_forgotten(user_id, room_id).await? {
		return Ok(Rows::Unchanged);
	}

	let metadata = &self.services.metadata;
	let forced = self
		.services
		.config
		.rooms
		.forget_forced_upon_leave;

	let restricted = metadata
		.is_disabled(room_id)
		.or(metadata.is_banned(room_id));

	let forget = self.services.globals.user_is_local(user_id) && (forced || restricted.await);
	let state = if forget { LeftState::Forgotten } else { LeftState::Empty };
	let ended = self.replaced_end(room_id, user_id).await?;

	Ok(Rows::Left(Left { state, ended }))
}

/// Reads how a local user's last join ended, for a transition that may replace
/// the departure recorded for it.
///
/// It is read before the transition, under the room's state lock the caller
/// holds. A remote user's view is not judged here, so theirs is not kept.
#[implement(super::super::Service)]
#[tracing::instrument(skip(self), level = "trace")]
async fn replaced_end(&self, room_id: &RoomId, user_id: &UserId) -> Result<JoinEnd> {
	self.services
		.globals
		.user_is_local(user_id)
		.then_async(|| self.join_end(room_id, user_id))
		.map(Option::transpose)
		.map_ok(Option::unwrap_or_default)
		.await
}

#[implement(super::super::Service)]
async fn prepare_knock(
	&self,
	user_id: &UserId,
	room_id: &RoomId,
	last_state: StrippedRoomState,
) -> Result<Rows<'static>> {
	let states = &self.db.userroomid_knockedstate;
	let state = self.stripped_state_row(states, user_id, room_id, last_state);
	let ended = self.replaced_end(room_id, user_id);
	let (state, ended) = try_join(state, ended).await?;

	Ok(Rows::Knocked(Knocked { state, ended }))
}

/// Reads an invite's stored state, kept when the invite carries none, and
/// merges its routing hints with the room's.
///
/// A blanked row would lose the sender the read side judges the invite by.
#[implement(super::super::Service)]
async fn prepare_invite<'a>(
	&self,
	user_id: &UserId,
	room_id: &RoomId,
	Invite { last_state, invite_via, invite_event }: Invite<'a>,
) -> Result<Rows<'a>> {
	let states = &self.db.userroomid_invitestate;
	let state = self.stripped_state_row(states, user_id, room_id, last_state);
	let via = invite_via
		.filter(is_not_empty!())
		.map_async(|servers| self.invite_via_row(room_id, servers));

	let ended = self.replaced_end(room_id, user_id);
	let (state, via, ended) = try_join3(state, via.map(Option::transpose), ended).await?;

	Ok(Rows::Invited(Invited { state, event: invite_event, via, ended }))
}

/// The stripped state a membership row stores.
///
/// A replay carrying no stripped state must not blank a row that has some, so
/// missing or empty state keeps the row's stored value. A probe that fails to
/// read the row is an error, not an absence.
#[implement(super::super::Service)]
async fn stripped_state_row(
	&self,
	states: &Arc<Map>,
	user_id: &UserId,
	room_id: &RoomId,
	last_state: StrippedRoomState,
) -> Result<Vec<u8>> {
	let last_state = last_state.filter(is_not_empty!());
	let stored = last_state
		.is_none()
		.then_async(|| states.qry(&(user_id, room_id)))
		.await
		.transpose()
		.optional()?
		.flatten();

	let state = stored
		.as_deref()
		.map(<[u8]>::to_vec)
		.unwrap_or_else(|| {
			serialize_to_vec(Json(last_state.unwrap_or_default()))
				.expect("failed to serialize stripped state")
		});

	Ok(state)
}
