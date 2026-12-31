// Fires in clap's Subcommand derive output, which an item-level allow does not reach.
#![expect(clippy::large_unopt_stack_frames)]

mod add_email;
mod clear_one_time_keys;
mod create_user;
mod deactivate;
mod deactivate_all;
mod del_email;
mod delete_device;
mod delete_room_tag;
mod erasure;
mod force_demote;
mod force_join_all_local_users;
mod force_join_list_of_local_users;
mod force_join_room;
mod force_leave_room;
mod force_promote;
mod get_room_tags;
mod last_active;
mod list_joined_rooms;
mod list_users;
mod make_user_admin;
mod put_room_tag;
mod reactivate;
mod redact_event;
mod redact_recent;
mod refresh_profile;
mod reject_invites;
mod reset_password;
mod revoke_admin;
mod set_profile_key;
mod unerase;

use std::num::NonZeroUsize;

use clap::{ArgAction, ArgGroup, Subcommand, ValueEnum};
use futures::{FutureExt, StreamExt, TryFutureExt};
use ruma::{
	OwnedDeviceId, OwnedEventId, OwnedRoomId, OwnedRoomOrAliasId, OwnedServerName, OwnedUserId,
	RoomId, RoomOrAliasId, UserId,
};
use tuwunel_core::{
	Result, debug_warn,
	utils::{IterStream, ReadyExt},
};
use tuwunel_service::{Services, membership::Join, profile::Propagation};

use crate::{Context, admin_command_dispatch};

const AUTO_GEN_PASSWORD_LENGTH: usize = 25;
const BULK_JOIN_REASON: &str = "Bulk force joining this room as initiated by the server admin.";

#[derive(Copy, Clone, Debug, Eq, PartialEq, ValueEnum)]
pub(super) enum PropagateTo {
	/// Send a member event to every joined room.
	All,

	/// Send a member event only to rooms whose current per-room value matches
	/// the user's prior global value.
	Unchanged,

	/// Send no member events; update the global profile only.
	None,
}

impl From<PropagateTo> for Propagation {
	fn from(propagate_to: PropagateTo) -> Self {
		match propagate_to {
			| PropagateTo::All => Self::All,
			| PropagateTo::Unchanged => Self::Unchanged,
			| PropagateTo::None => Self::None,
		}
	}
}

#[admin_command_dispatch]
#[derive(Debug, Subcommand)]
pub(super) enum UserCommand {
	/// - Create a new user
	#[clap(alias = "create")]
	CreateUser {
		/// Username of the new user
		username: String,
		/// Password of the new user, if unspecified one is generated
		password: Option<String>,
	},

	/// - Reset user password
	///
	/// Logs out every device of the user unless `--no-logout-devices` is given.
	ResetPassword {
		/// Keep the user's devices logged in
		#[arg(long = "no-logout-devices", action = ArgAction::SetFalse)]
		logout_devices: bool,

		/// Username of the user for whom the password should be reset
		username: String,

		/// New password for the user, if unspecified one is generated
		password: Option<String>,
	},

	/// - Bind an email address to a local user without verification
	AddEmail {
		/// Local user to bind the email address to
		username: String,
		/// Email address to bind
		address: String,
	},

	/// - Remove an email address binding from a local user
	DelEmail {
		/// Local user to remove the email address from
		username: String,
		/// Email address to remove
		address: String,
	},

	/// - Deactivate a user
	///
	/// User will be removed from all rooms by default.
	/// Use --no-leave-rooms to not leave all rooms by default.
	Deactivate {
		#[arg(short, long)]
		no_leave_rooms: bool,
		user_id: String,
	},

	/// - Deactivate a list of users
	///
	/// Recommended to use in conjunction with list-local-users.
	///
	/// Users will be removed from joined rooms by default.
	///
	/// Can be overridden with --no-leave-rooms.
	///
	/// Removing a mass amount of users from a room may cause a significant
	/// amount of leave events. The time to leave rooms may depend significantly
	/// on joined rooms and servers.
	///
	/// This command needs a newline separated list of users provided in a
	/// Markdown code block below the command.
	DeactivateAll {
		#[arg(short, long)]
		/// Does not leave any rooms the user is in on deactivation
		no_leave_rooms: bool,
		#[arg(short, long)]
		/// Also deactivate admin accounts and will assume leave all rooms too
		force: bool,
	},

	/// - Reactivate a deactivated user, without a password
	///
	/// Devices, rooms, the profile and admin rights that deactivation removed
	/// do not come back.
	Reactivate {
		user_id: String,
	},

	/// - Show the MSC4025 erasure state of a local user
	Erasure {
		user_id: String,
	},

	/// - Clear the MSC4025 erasure marker of a local user, restoring the
	///   unredacted view of their events
	Unerase {
		user_id: String,
	},

	/// - Deletes a user's device.
	DeleteDevice {
		user_id: OwnedUserId,
		device_id: OwnedDeviceId,
	},

	/// - Clear the one-time keys of every local device, or of one user's
	///   devices
	///
	/// Run it after restoring the database from a backup: keys claimed since
	/// the backup was taken would otherwise be issued again, and messages
	/// encrypted with them cannot be decrypted. Clients upload new keys at
	/// their next sync, and fallback keys are kept; a device that never syncs,
	/// such as a dehydrated device, relies on its fallback key until replaced.
	ClearOneTimeKeys {
		/// Only this local user's devices
		username: Option<String>,
	},

	/// - List local users by recent activity.
	LastActive {
		#[arg(short, long)]
		limit: Option<usize>,
	},

	/// - List local users in the database
	#[clap(alias = "list")]
	ListUsers,

	/// - Lists all the rooms (local and remote) that the specified user is
	///   joined in
	ListJoinedRooms {
		user_id: String,
	},

	/// - Manually join a local user to a room.
	ForceJoinRoom {
		user_id: String,
		room: OwnedRoomOrAliasId,
	},

	/// - Manually leave a local user from a room.
	ForceLeaveRoom {
		user_id: String,
		room_id: OwnedRoomOrAliasId,
	},

	/// - Reject all pending invites for a local user.
	RejectInvites {
		user_id: String,

		/// Optional reason attached to each rejection.
		#[arg(long)]
		reason: Option<String>,
	},

	/// - Forces the specified user to drop their power levels to the room
	///   default, if their permissions allow and the auth check permits
	ForceDemote {
		user_id: String,
		room_id: OwnedRoomOrAliasId,
	},

	/// - Force promote
	ForcePromote {
		user_id: String,
		room_id: OwnedRoomOrAliasId,
	},

	/// - Grant server-admin privileges to a user.
	MakeUserAdmin {
		user_id: String,
	},

	/// - Revoke server-admin privileges from a user.
	RevokeAdmin {
		user_id: String,
	},

	/// - Set a user profile key (display name, avatar url, etc) to a value
	#[command(group(
		ArgGroup::new("value_or_clear")
			.required(true)
			.args(["value", "clear"]),
	))]
	SetProfileKey {
		/// User for whom the profile key should be set; a remote user accepts
		/// only `--clear`, without `--propagate-to`
		user_id: String,

		/// Profile key name (e.g. displayname, avatar_url, m.tz, or a custom
		/// key)
		key: String,

		/// Value to set (used as string if not parseable as JSON)
		value: Vec<String>,

		/// Remove the profile key instead of setting a value; a remote user's
		/// key returns on its next lookup if their server still serves it
		#[arg(short, long)]
		clear: bool,

		/// How to propagate the change to the user's joined rooms
		#[arg(short, long)]
		propagate_to: Option<PropagateTo>,
	},

	/// - Re-fetch a remote user's profile, dropping cached fields their server
	///   no longer serves
	RefreshProfile {
		/// Remote user whose cached profile should be refreshed
		user_id: OwnedUserId,
	},

	/// - Puts a room tag for the specified user and room ID.
	///
	/// This is primarily useful if you'd like to set your admin room
	/// to the special "System Alerts" section in Element as a way to
	/// permanently see your admin room without it being buried away in your
	/// favourites or rooms. To do this, you would pass your user, your admin
	/// room's internal ID, and the tag name `m.server_notice`.
	PutRoomTag {
		user_id: String,
		room_id: OwnedRoomId,
		tag: String,
	},

	/// - Deletes the room tag for the specified user and room ID
	DeleteRoomTag {
		user_id: String,
		room_id: OwnedRoomId,
		tag: String,
	},

	/// - Gets all the room tags for the specified user and room ID
	GetRoomTags {
		user_id: String,
		room_id: OwnedRoomId,
	},

	/// - Attempts to forcefully redact the specified event ID from the sender
	///   user
	///
	/// This is only valid for local users
	RedactEvent {
		event_id: OwnedEventId,
	},

	/// - Redact a local user's most recent unredacted messages in a room.
	///
	/// Counts plaintext and encrypted messages, excluding state events.
	/// Redactions are sent as the original sender, newest first.
	RedactRecent {
		user_id: String,
		room_id: OwnedRoomOrAliasId,
		count: NonZeroUsize,
	},

	/// - Force joins a specified list of local users to join the specified
	///   room.
	///
	/// Specify a codeblock of usernames.
	///
	/// Requires the `--yes-i-want-to-do-this` flag.
	ForceJoinListOfLocalUsers {
		room: OwnedRoomOrAliasId,

		#[arg(long)]
		yes_i_want_to_do_this: bool,
	},

	/// - Force joins all local users to the specified room.
	///
	/// Requires the `--yes-i-want-to-do-this` flag.
	ForceJoinAllLocalUsers {
		room: OwnedRoomOrAliasId,

		#[arg(long)]
		yes_i_want_to_do_this: bool,
	},
}

/// Joins the users to one room in turn, and reports how many joins failed.
///
/// A failed join is logged and counted, and the rest go on.
#[tracing::instrument(level = "debug", skip_all)]
async fn bulk_join(
	context: &Context<'_>,
	user_ids: &[OwnedUserId],
	room: &RoomOrAliasId,
	room_id: &RoomId,
	servers: &[OwnedServerName],
) -> Result {
	let join = |user_id| {
		let join = Join {
			sender_user: user_id,
			room_id,
			orig_room_id: Some(room),
			reason: Some(BULK_JOIN_REASON.into()),
			servers,
			is_appservice: false,
			extra_content: None,
		};

		context
			.services
			.membership
			.join(join)
			.inspect_err(move |e| {
				// The command's reply shows the message of a captured line, not its fields.
				debug_warn!("Failed force joining {user_id} to {room_id} during bulk join: {e}");
			})
	};

	let joined = user_ids
		.iter()
		.map(AsRef::as_ref)
		.stream()
		.then(join)
		.ready_filter(Result::is_ok)
		.count()
		.await;

	let failed = user_ids.len().saturating_sub(joined);

	write!(
		context,
		"{joined} local users have been joined to {room_id}. {failed} joins failed.",
	)
	.await
}

async fn deactivate_user(services: &Services, user_id: &UserId, no_leave_rooms: bool) -> Result {
	if !no_leave_rooms {
		services
			.deactivate
			.full_deactivate(user_id, false)
			.boxed()
			.await?;
	} else {
		services.users.deactivate_account(user_id).await?;
	}

	Ok(())
}
