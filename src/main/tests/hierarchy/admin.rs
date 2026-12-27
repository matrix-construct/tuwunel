//! Tests the listing an admin gets.
//!
//! The admin route takes the same walk under the server's own name. It takes the
//! same page tokens, but nothing keeps an admin out of a room.

use reqwest::{Response, StatusCode};
use serde_json::Value;
use tuwunel_core::{
	Result,
	ruma::{RoomId, room_id},
};

use super::{
	super::{
		client::{accepted, field},
		refused::refused,
	},
	World, boot_world, names,
};

/// An admin's page token is refused as a user's is.
///
/// It needs the `max_depth` it was issued for, and none if it was issued for
/// none.
#[test]
fn an_unknown_token_is_refused_to_an_admin() -> Result {
	boot_world("hierarchy-admin-tokens", async |world| {
		let space_id = world.space_of_one().await?;

		promote(world).await?;

		let unreadable = admin(world, &space_id, "from=nonsense").await?;

		refused(unreadable, StatusCode::BAD_REQUEST, "M_INVALID_PARAM").await?;

		for (depth, other) in [("", "&max_depth=2"), ("&max_depth=1", "")] {
			let first = admin(world, &space_id, &format!("limit=1{depth}")).await?;
			let first: Value = accepted(first).await?;
			let from = format!("limit=1&from={}", field(&first, "next_batch")?);
			let changed = admin(world, &space_id, &format!("{from}{other}")).await?;
			let second = admin(world, &space_id, &format!("{from}{depth}")).await?;

			refused(changed, StatusCode::BAD_REQUEST, "M_INVALID_PARAM").await?;
			assert_eq!(names(&accepted(second).await?), ["one"], "depth {depth:?}");
		}

		Ok(())
	})
}

/// An admin is told that a room is missing, and is served while banned.
///
/// The client route gives both one refusal.
#[test]
fn an_admin_is_kept_out_of_no_room() -> Result {
	boot_world("hierarchy-admin-access", async |world| {
		let space_id = world.banned_space().await?;

		promote(world).await?;

		let missing = admin(world, room_id!("!unknown:localhost"), "").await?;
		let banned = admin(world, &space_id, "").await?;

		refused(missing, StatusCode::NOT_FOUND, "M_NOT_FOUND").await?;
		assert_eq!(names(&accepted(banned).await?), ["root"]);

		Ok(())
	})
}

#[tracing::instrument(level = "debug", skip_all)]
async fn promote(world: &World<'_>) -> Result {
	world
		.services
		.admin
		.make_user_admin(&world.reader_id)
		.await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn admin(world: &World<'_>, room_id: &RoomId, query: &str) -> Result<Response> {
	let base = world.reader.base;
	let url = format!("{base}/_synapse/admin/v1/rooms/{room_id}/hierarchy?{query}");

	world.reader.get_url(&url).await
}
