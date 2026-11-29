//! Reads the sender of a stored invite from its stripped state.
//!
//! Only the invitee's own member event is read, the one entry of the invite
//! state the invite's origin check authenticated.

use ruma::{OwnedUserId, UserId, events::AnyStrippedStateEvent, serde::Raw};
use tuwunel_core::is_equal_to;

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
				.get_field::<&str>("state_key")
				.is_ok_and(|state_key| state_key.is_some_and(is_equal_to!(user_id.as_str())))
		})
		.filter_map(|event| event.deserialize().ok())
		.find_map(|event| match event {
			| AnyStrippedStateEvent::RoomMember(member) if member.state_key == user_id =>
				Some(member.sender),
			| _ => None,
		})
}
