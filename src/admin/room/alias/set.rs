use ruma::{ID_MAX_BYTES, OwnedRoomId};
use tuwunel_core::{Err, Result, err};

use super::parse_alias_from_localpart;
use crate::admin_command;

#[admin_command]
pub(super) async fn alias_set(
	&self,
	force: bool,
	room_id: OwnedRoomId,
	room_alias_localpart: String,
) -> Result {
	let room_alias = parse_alias_from_localpart(self.services, &room_alias_localpart)?;

	let former = self
		.services
		.alias
		.resolve_local_alias(&room_alias)
		.await
		.ok();

	// One over the limit from an older version can still be set again.
	if former.is_none() && room_alias.as_bytes().len() > ID_MAX_BYTES {
		return Err!("Room alias is longer than {ID_MAX_BYTES} bytes.");
	}

	if let Some(id) = &former
		&& !force
	{
		return Err!(
			"Refusing to overwrite in use alias for {id}, use -f or --force to overwrite"
		);
	}

	self.services
		.alias
		.set_alias(&room_alias, &room_id)
		.await
		.map_err(|err| err!("Failed to set alias: {err}"))?;

	match former {
		| Some(id) => write!(self, "Successfully overwrote alias (formerly {id})").await,
		| None => self.write_str("Successfully set alias").await,
	}
}
