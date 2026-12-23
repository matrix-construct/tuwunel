use tuwunel_core::{Result, err, result::NotFound};

use super::parse_alias_from_localpart;
use crate::admin_command;

#[admin_command]
pub(super) async fn alias_remove(&self, room_alias_localpart: String) -> Result {
	let room_alias = parse_alias_from_localpart(self.services, &room_alias_localpart)?;

	let room_id = self
		.services
		.alias
		.remove_alias(&room_alias)
		.await
		.present()?
		.ok_or_else(|| err!("Alias isn't in use."))?;

	write!(self, "Removed alias from {room_id}").await
}
