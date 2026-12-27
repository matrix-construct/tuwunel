//! Tests the filter of sliding sync for the rooms of a space.
//!
//! It takes the same rooms for children as the listing of the space does.

use serde_json::{Map, Value, json};
use tuwunel_core::{Result, ruma::RoomId};

use super::{World, boot_world, names, public, space};

/// Only the children of a space pass the filter for it.
///
/// A room taken out of the space does not, nor does one the space gives no server
/// for, or one that an ordinary room names.
#[test]
fn the_spaces_filter_takes_only_children() -> Result {
	boot_world("hierarchy-filter", async |world| {
		let space_id = world.owner.create_room(&space("root")).await?;
		let plain = world.owner.create_room(&public("plain")).await?;
		let cleared = world
			.child(&space_id, &public("cleared"), "a")
			.await?;

		let unrouted = world
			.child(&space_id, &public("unrouted"), "b")
			.await?;

		world
			.child(&space_id, &public("kept"), "c")
			.await?;

		world
			.child(&plain, &public("unlisted"), "a")
			.await?;

		for (child, content) in [(cleared, json!({})), (unrouted, json!({ "via": [] }))] {
			world
				.owner
				.put_state(&space_id, "m.space.child", child.as_str(), &content)
				.await?;
		}

		let of_space = filtered(world, &space_id).await?;
		let of_plain = filtered(world, &plain).await?;

		assert_eq!(names(&of_space), ["kept"]);
		assert_eq!(names(&of_plain), [""; 0]);

		Ok(())
	})
}

/// Syncs the owner's rooms under the filter, in the shape of a listing's page.
///
/// The filter names `parent` as its only space.
#[tracing::instrument(level = "debug", skip_all)]
async fn filtered(world: &World<'_>, parent: &RoomId) -> Result<Value> {
	let url = world
		.owner
		.client_url("unstable/", "org.matrix.simplified_msc3575/sync?timeout=0");

	let list = json!({
		"ranges": [[0, 9]],
		"timeline_limit": 0,
		"required_state": [],
		"filters": { "spaces": [parent] },
	});

	let body = json!({ "lists": { "children": list } });
	let answer: Value = world.owner.post_json(&url, &body).await?;
	let rooms: Vec<_> = answer["rooms"]
		.as_object()
		.into_iter()
		.flat_map(Map::values)
		.collect();

	Ok(json!({ "rooms": rooms }))
}
