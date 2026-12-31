//! Tests which rooms a listing shows to someone who is in none of them.
//!
//! The same rule serves a summary built here, a stored one and one another
//! server sent.

use serde_json::{Value, json};
use tuwunel_core::Result;

use super::{World, boot_world, names, page, private, space};

/// An invite-only room is listed to a stranger while anyone may read it.
///
/// It holds for a summary this server builds, for a stored one, and for one
/// another server sent. Without that visibility the room stays hidden.
#[test]
fn a_world_readable_room_is_listed_to_a_stranger() -> Result {
	boot_world("hierarchy-access", async |world: &World<'_>| {
		let space_id = world.owner.create_room(&space("root")).await?;

		for (body, order) in [(world_readable("ours"), "a"), (private("ours-hidden"), "b")] {
			world.child(&space_id, &body, order).await?;
		}

		for (name, order) in [("readable", "c"), ("hidden", "d")] {
			world.link_remote(&space_id, name, order).await?;
		}

		for request in ["built", "stored"] {
			let page = page(&world.reader, &space_id, "").await?;

			assert_eq!(names(&page), ["root", "ours", "readable"], "{request}");
			assert_eq!(page["rooms"][0]["num_joined_members"], 1, "{request}");
		}

		Ok(())
	})
}

fn world_readable(name: &str) -> Value {
	json!({
		"name": name,
		"preset": "private_chat",
		"initial_state": [{
			"type": "m.room.history_visibility",
			"state_key": "",
			"content": { "history_visibility": "world_readable" },
		}],
	})
}
