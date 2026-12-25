use ruma::OwnedRoomId;
use tuwunel_core::{Result, utils::result::NotFound};

use crate::{admin_command, utils::parse_active_local_user_id};

#[admin_command]
pub(super) async fn get_room_tags(&self, user_id: String, room_id: OwnedRoomId) -> Result {
	let user_id = parse_active_local_user_id(self.services, &user_id).await?;

	let tags = self
		.services
		.account_data
		.get_room_tags(&user_id, &room_id)
		.await
		.present()?
		.unwrap_or_default();

	write!(self, "```\n{tags:#?}\n```").await
}
