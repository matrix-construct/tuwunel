use ruma::OwnedRoomOrAliasId;
use tuwunel_core::{Err, Result};

use crate::{admin_command, utils::parse_local_user_id};

#[admin_command]
pub(super) async fn force_demote(&self, user_id: String, room_id: OwnedRoomOrAliasId) -> Result {
	let user_id = parse_local_user_id(self.services, &user_id)?;
	let room_id = self
		.services
		.alias
		.maybe_resolve(&room_id)
		.await?;

	let Some(event_id) = self
		.services
		.deactivate
		.demote_room(&user_id, &room_id)
		.await?
	else {
		return Err!(
			"User {user_id} has no power level of their own to give up in {room_id}, or may not \
			 change it."
		);
	};

	write!(
		self,
		"User {user_id} demoted themselves to the room default power level in {room_id} - \
		 {event_id}"
	)
	.await
}
