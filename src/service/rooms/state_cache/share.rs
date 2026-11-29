//! These checks tell whether a server shares a room or a pending invite with a
//! user.
//!
//! They walk the user's joined and invited rooms, never the server's, and read
//! an invite's sender only from the invitee's own stripped member event, the
//! one entry of the invite state the invite's origin check authenticated.

use std::borrow::Cow;

use futures::StreamExt;
use ruma::{OwnedUserId, RoomId, ServerName, UserId, events::AnyStrippedStateEvent, serde::Raw};
use serde::Deserialize;
use tuwunel_core::{
	implement,
	utils::stream::{BroadbandExt, ReadyExt},
};

/// The state key of a stripped event, borrowed unless its JSON escapes it.
#[derive(Deserialize)]
struct StateKey<'a> {
	#[serde(borrow)]
	state_key: Cow<'a, str>,
}

/// Tests whether a server shares a joined room or a pending invite with a user.
///
/// A room counts when the user is joined or invited there and one of the
/// server's users is joined or invited there too; an invite also counts when
/// one of the server's users sent it. Knocks, departures and bans count for
/// neither side.
///
/// In a room the user is only invited to, its members count only while a local
/// user is joined there, since a room every local user has left keeps the
/// membership it last saw. The invite search runs only when the joined-room
/// search finds no match, and rows that cannot be read count as not shared.
#[implement(super::Service)]
#[tracing::instrument(skip(self), level = "trace")]
pub async fn server_shares_room_with(&self, server: &ServerName, user_id: &UserId) -> bool {
	let joined = self
		.rooms_joined(user_id)
		.map(ToOwned::to_owned)
		.broad_any(async |room_id| {
			self.server_joined_or_invited(server, &room_id)
				.await
		});

	// Built on demand: constructing the stream already seeks its cursor.
	let invited = || {
		self.rooms_invited_state(user_id)
			.broad_any(async |(room_id, invite_state)| {
				invite_sender(user_id, &invite_state)
					.is_some_and(|sender| sender.server_name().eq(server))
					|| self
						.resident_joined_or_invited(server, &room_id)
						.await
			})
	};

	joined.await || invited().await
}

/// Tests whether any of a server's users is joined or invited to a room a
/// local user is joined to.
///
/// The local test comes first, so a room every local user has left answers
/// false without reading the membership it last saw.
#[implement(super::Service)]
async fn resident_joined_or_invited(&self, server: &ServerName, room_id: &RoomId) -> bool {
	self.server_in_room(self.services.globals.server_name(), room_id)
		.await
		&& self
			.server_joined_or_invited(server, room_id)
			.await
}

/// Tests whether any of a server's users is joined or invited to a room.
///
/// The joined test is a point lookup; the room's invite rows are read only
/// when it fails, until the first match. Storage failures read as absent rows.
#[implement(super::Service)]
#[tracing::instrument(skip(self), level = "trace")]
pub async fn server_joined_or_invited(&self, server: &ServerName, room_id: &RoomId) -> bool {
	self.server_in_room(server, room_id).await
		|| self
			.room_members_invited(room_id)
			.ready_any(|user_id| user_id.server_name().eq(server))
			.await
}

/// Returns the sender of the stripped membership event inviting `user_id`.
///
/// The last matching entry wins. An invite this server recorded after the
/// federation route began sanitising stripped state holds one entry for this
/// cell, our own copy of the signed membership PDU, whose sender the origin
/// check authenticated. An invite stored before that may also carry entries the
/// inviting server sent ahead of our copy. The array has no ordering semantics
/// in the spec, so reading the last match is what keeps those stored invites
/// answering with the authenticated sender too.
#[must_use]
pub fn invite_sender(
	user_id: &UserId,
	invite_state: &[Raw<AnyStrippedStateEvent>],
) -> Option<OwnedUserId> {
	invite_state
		.iter()
		.rev()
		.filter(|event| {
			event
				.deserialize_as_unchecked()
				.is_ok_and(|StateKey { state_key }: StateKey<'_>| state_key == user_id.as_str())
		})
		.filter_map(|event| event.deserialize().ok())
		.find_map(|event| match event {
			| AnyStrippedStateEvent::RoomMember(member) if member.state_key == user_id =>
				Some(member.sender),
			| _ => None,
		})
}
