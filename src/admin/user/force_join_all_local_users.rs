use futures::StreamExt;
use ruma::{OwnedRoomOrAliasId, UserId};
use tuwunel_core::{Err, Result, utils::ReadyExt};

use super::bulk_join;
use crate::admin_command;

#[admin_command]
pub(super) async fn force_join_all_local_users(
	&self,
	room: OwnedRoomOrAliasId,
	yes_i_want_to_do_this: bool,
) -> Result {
	if !yes_i_want_to_do_this {
		return Err!(
			"You must pass the --yes-i-want-to-do-this-flag to ensure you really want to force \
			 bulk join all local users.",
		);
	}

	let (room_id, servers) = self
		.services
		.alias
		.maybe_resolve_with_servers(&room, None)
		.await?;

	if !self.services.state_cache.resident(&room_id).await {
		return Err!("We are not joined in this room.");
	}

	let user_ids: Vec<_> = self
		.services
		.users
		.list_local_users()
		.ready_filter(|&user_id| user_id != self.services.globals.server_user)
		.map(UserId::to_owned)
		.collect()
		.await;

	bulk_join(self, &user_ids, &room, &room_id, &servers).await
}
