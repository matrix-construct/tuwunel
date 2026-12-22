use futures::FutureExt;
use ruma::{
	Int, OwnedUserId, RoomId, UserId,
	events::{
		StateEventType,
		room::{
			member::{MembershipState, RoomMemberEventContent},
			power_levels::{RoomPowerLevels, RoomPowerLevelsEventContent, UserPowerLevel},
		},
	},
};
use tuwunel_core::{
	Err, Result, boxed, debug_info, debug_warn, err, error, implement, is_equal_to,
	result::NotFound,
	utils::{FutureBoolExt, future::ReadyBoolExt, stream::ReadyExt},
};
use tuwunel_matrix::pdu::PduBuilder;

use super::notices::text_markdown;
use crate::rooms::state::RoomMutexGuard;

/// Invite the user to the tuwunel admin room.
///
/// This is equivalent to granting server admin privileges. A local user must
/// already hold an account, or the grant would wait for whoever registers the
/// name.
#[implement(super::Service)]
// cross-crate codegen firewall, cold arm, size firewall
#[boxed]
pub async fn make_user_admin<'a>(&'a self, user_id: &'a UserId) -> Result {
	let is_local = self.services.globals.user_is_local(user_id);

	if is_local && !self.services.users.exists(user_id).await {
		return Err!(Request(NotFound("User {user_id} does not exist on this server.")));
	}

	let Ok(room_id) = self.get_admin_room().await else {
		debug_warn!(
			"make_user_admin was called without an admin room being available or created"
		);
		return Ok(());
	};

	let state_lock = self.services.state.mutex.lock(&room_id).await;

	self.grant_admin(user_id, &room_id, &state_lock)
		.await
}

/// Grants admin to a newly registered user when the server user is alone in
/// the admins room, returning whether it granted.
///
/// The joined count is read under the room's state lock, which every membership
/// change to the room holds, and the grant's force-join raises it under the
/// same guard, so of concurrent registrations only one is granted. A name
/// already invited to the room keeps its invite and is not joined, as with
/// `make_user_admin`, so the count stays one. The caller has created the
/// account.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip(self))]
pub(crate) async fn make_first_user_admin(&self, user_id: &UserId) -> Result<bool> {
	let Ok(room_id) = self.get_admin_room().await else {
		return Ok(false);
	};

	let state_lock = self.services.state.mutex.lock(&room_id).await;
	let first = self
		.services
		.state_cache
		.room_joined_count(&room_id)
		.map(|count| count.is_ok_and(is_equal_to!(1)))
		.await;

	if first {
		self.grant_admin(user_id, &room_id, &state_lock)
			.boxed() // cold arm, size firewall
			.await?;
	}

	Ok(first)
}

/// Grants server admin to a user under the admins room's state lock, which the
/// caller holds.
///
/// The lock is not reentrant, so each entry takes it once and hands the guard
/// down: the membership check, the invite and join, the power levels and the
/// welcome notice all run under it.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip(self, state_lock))]
async fn grant_admin(
	&self,
	user_id: &UserId,
	room_id: &RoomId,
	state_lock: &RoomMutexGuard,
) -> Result {
	let is_joined = self
		.services
		.state_cache
		.is_joined(user_id, room_id);

	let is_invited = self
		.services
		.state_cache
		.is_invited(user_id, room_id);

	let already_member = is_joined.or(is_invited).await;

	if !already_member {
		self.invite_new_admin(user_id, room_id, state_lock)
			.await?;
	}

	let server_user: &UserId = self.services.globals.server_user.as_ref();

	let mut room_power_levels = self
		.services
		.state_accessor
		.room_state_get_content::<RoomPowerLevelsEventContent>(
			room_id,
			&StateEventType::RoomPowerLevels,
			"",
		)
		.await
		.unwrap_or_default();

	let server_level = 69420.into();
	let admin_level = 100.into();
	let already_granted = room_power_levels.users.get(server_user) == Some(&server_level)
		&& room_power_levels.users.get(user_id) == Some(&admin_level);

	if !already_granted {
		room_power_levels
			.users
			.insert(server_user.into(), server_level);
		room_power_levels
			.users
			.insert(user_id.into(), admin_level);

		self.services
			.timeline
			.build_and_append_pdu(
				PduBuilder::state(String::new(), &room_power_levels),
				server_user,
				room_id,
				state_lock,
			)
			.await?;
	}

	// Set room tag
	let room_tag = self
		.services
		.server
		.config
		.admin
		.room
		.tag
		.as_str();

	if !already_granted
		&& !room_tag.is_empty()
		&& let Err(e) = self
			.services
			.account_data
			.set_room_tag(user_id, room_id, room_tag.into(), None)
			.await
	{
		error!(?room_id, ?user_id, ?room_tag, "Failed to set tag for admin grant: {e}");
	}

	if !already_member && self.services.server.config.admin.room.notices {
		let welcome_message = "## Thank you for trying out tuwunel!\n\nTuwunel is a continuation of conduwuit which was technically a hard fork of Conduit.\n\nHelpful links:\n> GitHub Repo: https://github.com/matrix-construct/tuwunel\n> Documentation: https://matrix-construct.github.io/tuwunel\n> Report issues: https://github.com/matrix-construct/tuwunel/issues\n\nFor a list of available commands, send the following message in this room: `!admin --help`";

		// Send welcome message
		self.services
			.timeline
			.build_and_append_pdu(
				PduBuilder::timeline(&text_markdown(welcome_message)),
				server_user,
				room_id,
				state_lock,
			)
			.await?;
	}

	Ok(())
}

/// Grant room admin powers to a target by impersonating the highest-powered
/// local member.
///
/// The target is granted the impersonated member's power level (100 when that
/// member is a room-version 12 creator with infinite power), sent as a new
/// `m.room.power_levels` from that member. When the room is non-public and the
/// target is neither joined nor invited, the target is invited first.
#[implement(super::Service)]
pub async fn make_room_admin(&self, room_id: &RoomId, target: &UserId) -> Result {
	let power_levels = self
		.services
		.state_accessor
		.get_power_levels(room_id)
		.await?;

	let sender = self
		.services
		.state_cache
		.local_users_in_room(room_id)
		.ready_fold(None, |best: Option<(OwnedUserId, UserPowerLevel)>, user| {
			let level = power_levels.for_user(user);
			match best {
				| Some((_, best_level)) if best_level >= level => best,
				| _ => Some((user.to_owned(), level)),
			}
		})
		.await;

	let Some((sender, _)) = sender else {
		return Err!(Request(InvalidParam("Server not in room")));
	};

	// Refuse before inviting when the chosen member cannot grant at all.
	grantable_level(&power_levels, &sender)?;

	let is_joined = self
		.services
		.state_cache
		.is_joined(target, room_id);

	let is_invited = self
		.services
		.state_cache
		.is_invited(target, room_id);

	let is_public = self.services.metadata.is_public(room_id);

	// The membership probes lead; the public check is the multi-read leg.
	let needs_invite = is_joined
		.is_false()
		.and2(is_invited.is_false(), is_public.is_false());

	if needs_invite.await {
		self.services
			.membership
			.invite(&sender, target, room_id, None, false)
			.await?;
	}

	// After the invite, which locks this room's state itself; levels re-read under it.
	let state_lock = self.services.state.mutex.lock(room_id).await;

	let power_levels = self
		.services
		.state_accessor
		.get_power_levels(room_id)
		.await?;

	let grant_level = grantable_level(&power_levels, &sender)?;

	let mut content = self
		.services
		.state_accessor
		.room_state_get_content::<RoomPowerLevelsEventContent>(
			room_id,
			&StateEventType::RoomPowerLevels,
			"",
		)
		.await
		.unwrap_or_default();

	content.users.insert(target.into(), grant_level);

	self.services
		.timeline
		.build_and_append_pdu(
			PduBuilder::state(String::new(), &content),
			&sender,
			room_id,
			&state_lock,
		)
		.await
		.map(|_| ())
}

/// The power level `sender` grants, refused when it cannot send
/// `m.room.power_levels`.
///
/// A room-version 12 creator's infinite power grants 100.
fn grantable_level(power_levels: &RoomPowerLevels, sender: &UserId) -> Result<Int> {
	if !power_levels.user_can_send_state(sender, StateEventType::RoomPowerLevels) {
		return Err!(Request(InvalidParam(
			"No local admin in room with power to update power levels"
		)));
	}

	match power_levels.for_user(sender) {
		| UserPowerLevel::Infinite => Ok(100.into()),
		| UserPowerLevel::Int(level) => Ok(level),
	}
}

#[implement(super::Service)]
async fn invite_new_admin(
	&self,
	user_id: &UserId,
	room_id: &RoomId,
	state_lock: &RoomMutexGuard,
) -> Result {
	let server_user = self.services.globals.server_user.as_ref();

	// if this is our local user, just forcefully join them in the room. otherwise,
	// invite the remote user.
	if self.services.globals.user_is_local(user_id) {
		debug_info!("Inviting local user {user_id} to admin room {room_id}");
		self.services
			.timeline
			.build_and_append_pdu(
				PduBuilder::state(
					String::from(user_id),
					&RoomMemberEventContent::new(MembershipState::Invite),
				),
				server_user,
				room_id,
				state_lock,
			)
			.await?;

		debug_info!("Force joining local user {user_id} to admin room {room_id}");
		self.services
			.timeline
			.build_and_append_pdu(
				PduBuilder::state(
					String::from(user_id),
					&RoomMemberEventContent::new(MembershipState::Join),
				),
				user_id,
				room_id,
				state_lock,
			)
			.await?;
	} else {
		debug_info!("Inviting remote user {user_id} to admin room {room_id}");
		self.services
			.timeline
			.build_and_append_pdu(
				PduBuilder::state(
					user_id.to_string(),
					&RoomMemberEventContent::new(MembershipState::Invite),
				),
				server_user,
				room_id,
				state_lock,
			)
			.await?;
	}

	Ok(())
}

/// Demote an admin, removing its rights.
///
/// Returns whether there was a grant to revoke. A user holding no invite, knock
/// or join in the admin room has none, nor does anyone while there is no admin
/// room, so the demotion is already done and nothing is written. The server
/// user is refused, since the admin room exists only while the server user
/// stays joined.
#[implement(super::Service)]
pub async fn revoke_admin(&self, user_id: &UserId) -> Result<bool> {
	use MembershipState::{Invite, Join, Knock, Leave};

	if user_id == self.services.globals.server_user {
		return Err!(Request(InvalidParam("The server user's admin rights cannot be revoked.")));
	}

	let Some(room_id) = self.get_admin_room().await.present()? else {
		return Ok(false);
	};

	let state_lock = self.services.state.mutex.lock(&room_id).await;

	let Some(event) = self
		.services
		.state_accessor
		.get_member(&room_id, user_id)
		.await
		.present()
		.map_err(|e| err!(error!(?e, "Failure occurred while attempting revoke.")))?
		.filter(|event| matches!(event.membership, Invite | Knock | Join))
	else {
		return Ok(false);
	};

	self.services
		.timeline
		.build_and_append_pdu(
			PduBuilder::state(user_id.to_string(), &RoomMemberEventContent {
				membership: Leave,
				reason: Some("Admin Revoked".into()),
				is_direct: false,
				join_authorized_via_users_server: None,
				third_party_invite: None,
				..event
			}),
			self.services.globals.server_user.as_ref(),
			&room_id,
			&state_lock,
		)
		.boxed() // size firewall
		.await
		.map(|_| true)
}
