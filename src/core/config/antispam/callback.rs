//! The callbacks of the `synapse-http-antispam` module, by the names on their
//! routes, with what the server does with each.
//!
//! A callback's name is the last segment of its route under a receiver's
//! prefix. Each carries whether a seat asks it, the text of its refusal, and
//! whether a fault admits the action when `fail_open` does not say.

use serde::Deserialize;

use crate::implement;

/// A callback of the `synapse-http-antispam` module, named as on its routes.
///
/// Every name the module defines loads, so a block ported from Synapse loads
/// unchanged; a name the server has no seat for is never asked.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd)]
#[serde(rename_all = "snake_case")]
pub enum Callback {
	/// A user invites someone.
	UserMayInvite,

	/// A local user joins a room.
	UserMayJoinRoom,

	/// A remote server invites a local user.
	FederatedUserMayInvite,

	/// An event is sent or received.
	CheckEventForSpam,

	/// A local user creates or upgrades a room.
	UserMayCreateRoom,

	/// A local user creates a room alias.
	UserMayCreateRoomAlias,

	/// A local user publishes a room in the directory.
	UserMayPublishRoom,

	/// A user logs in.
	CheckLoginForSpam,

	/// A local user invites a third-party identifier.
	#[serde(rename = "user_may_send_3pid_invite")]
	UserMaySend3pidInvite,

	/// A username is searched for; never asked.
	CheckUsernameForSpam,

	/// A join is vetoed under `check_all_joins`.
	AcceptMakeJoin,
}

impl Callback {
	/// Every callback the module defines.
	pub const ALL: [Self; 11] = [
		Self::UserMayInvite,
		Self::UserMayJoinRoom,
		Self::FederatedUserMayInvite,
		Self::CheckEventForSpam,
		Self::UserMayCreateRoom,
		Self::UserMayCreateRoomAlias,
		Self::UserMayPublishRoom,
		Self::CheckLoginForSpam,
		Self::UserMaySend3pidInvite,
		Self::CheckUsernameForSpam,
		Self::AcceptMakeJoin,
	];
}

/// The callback's position in [`Callback::ALL`], for tables indexed by
/// callback.
///
/// Each arm must stay equal to its callback's place in the list when a
/// callback is added or the list reordered; a test pins the two together.
impl From<Callback> for usize {
	fn from(callback: Callback) -> Self {
		match callback {
			| Callback::UserMayInvite => 0,
			| Callback::UserMayJoinRoom => 1,
			| Callback::FederatedUserMayInvite => 2,
			| Callback::CheckEventForSpam => 3,
			| Callback::UserMayCreateRoom => 4,
			| Callback::UserMayCreateRoomAlias => 5,
			| Callback::UserMayPublishRoom => 6,
			| Callback::CheckLoginForSpam => 7,
			| Callback::UserMaySend3pidInvite => 8,
			| Callback::CheckUsernameForSpam => 9,
			| Callback::AcceptMakeJoin => 10,
		}
	}
}

/// The callback's name, the last segment of its route.
#[implement(Callback)]
#[must_use]
pub fn as_str(self) -> &'static str {
	match self {
		| Self::UserMayInvite => "user_may_invite",
		| Self::UserMayJoinRoom => "user_may_join_room",
		| Self::FederatedUserMayInvite => "federated_user_may_invite",
		| Self::CheckEventForSpam => "check_event_for_spam",
		| Self::UserMayCreateRoom => "user_may_create_room",
		| Self::UserMayCreateRoomAlias => "user_may_create_room_alias",
		| Self::UserMayPublishRoom => "user_may_publish_room",
		| Self::CheckLoginForSpam => "check_login_for_spam",
		| Self::UserMaySend3pidInvite => "user_may_send_3pid_invite",
		| Self::CheckUsernameForSpam => "check_username_for_spam",
		| Self::AcceptMakeJoin => "accept_make_join",
	}
}

/// Whether a seat asks the callback.
///
/// Every name loads, but one without a seat is never sent.
#[implement(Callback)]
#[must_use]
pub fn asked(self) -> bool {
	matches!(
		self,
		Self::UserMayInvite
			| Self::UserMayJoinRoom
			| Self::FederatedUserMayInvite
			| Self::CheckEventForSpam
			| Self::UserMayCreateRoom
			| Self::UserMayCreateRoomAlias
			| Self::UserMayPublishRoom
			| Self::CheckLoginForSpam
			| Self::AcceptMakeJoin
	)
}

/// The text a refusal carries when the receiver gave none.
///
/// Users see it as the reason their action was refused, so it names the
/// action and never the receiver.
#[implement(Callback)]
#[must_use]
pub fn refusal(self) -> &'static str {
	match self {
		| Self::UserMayInvite | Self::FederatedUserMayInvite | Self::UserMaySend3pidInvite =>
			"This invite was refused by the server's antispam service.",
		| Self::UserMayJoinRoom | Self::AcceptMakeJoin =>
			"This join was refused by the server's antispam service.",
		| Self::CheckEventForSpam => "This event was refused by the server's antispam service.",
		| Self::UserMayCreateRoom =>
			"This room creation was refused by the server's antispam service.",
		| Self::UserMayCreateRoomAlias =>
			"This room alias was refused by the server's antispam service.",
		| Self::UserMayPublishRoom =>
			"Publishing this room was refused by the server's antispam service.",
		| Self::CheckLoginForSpam => "This login was refused by the server's antispam service.",
		| Self::CheckUsernameForSpam =>
			"This username was refused by the server's antispam service.",
	}
}

/// Whether a fault admits the action when `fail_open` does not name the
/// callback.
///
/// Invites and the join veto fail closed; everything else fails open.
#[implement(Callback)]
#[must_use]
pub fn fails_open_by_default(self) -> bool {
	!matches!(
		self,
		Self::UserMayInvite
			| Self::FederatedUserMayInvite
			| Self::UserMaySend3pidInvite
			| Self::AcceptMakeJoin
	)
}
