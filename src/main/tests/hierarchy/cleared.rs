//! Tests that a room taken out of a space stays out.
//!
//! Clients take one out by redacting the child event, or by sending it again
//! without its `via` servers.

use serde_json::{Value, json};
use tuwunel_core::{Result, ruma::OwnedRoomId};

use super::{
	super::client::{Client, field},
	boot_world, names, page, public, space,
};

/// A redacted child event takes its room out of a listing already served.
///
/// The first listing stores the summary that the redaction has to drop.
#[test]
fn a_redacted_child_leaves_the_listing() -> Result {
	boot_world("hierarchy-redacted", async |world| {
		let space_id = world.owner.create_room(&space("root")).await?;
		let child = world.owner.create_room(&public("child")).await?;

		let ours = world.services.globals.server_name();
		let link = world
			.owner
			.put_state(&space_id, "m.space.child", child.as_str(), &json!({ "via": [ours] }))
			.await?;

		let before = page(&world.reader, &space_id, "").await?;

		world
			.owner
			.redact(&space_id, &link, "unlink")
			.await?;

		let after = page(&world.reader, &space_id, "").await?;

		assert_eq!(names(&before), ["root", "child"]);
		assert_eq!(names(&after), ["root"]);

		Ok(())
	})
}

/// Upgrading a space does not bring back a room taken out of it.
///
/// The new space keeps the room that is still in the old one.
#[test]
fn an_upgraded_space_leaves_out_a_cleared_child() -> Result {
	boot_world("hierarchy-upgraded", async |world| {
		let space_id = world.owner.create_room(&space("root")).await?;
		let cleared = world
			.child(&space_id, &public("cleared"), "a")
			.await?;

		world
			.child(&space_id, &public("kept"), "b")
			.await?;

		world
			.owner
			.put_state(&space_id, "m.space.child", cleared.as_str(), &json!({}))
			.await?;

		let upgraded = upgrade(&world.owner, &space_id).await?;
		let listed = page(&world.owner, &upgraded, "").await?;

		assert_eq!(names(&listed), ["root", "kept"]);

		Ok(())
	})
}

#[tracing::instrument(level = "debug", skip_all)]
async fn upgrade(owner: &Client<'_>, room_id: &OwnedRoomId) -> Result<OwnedRoomId> {
	let path = format!("rooms/{room_id}/upgrade");
	let answer: Value = owner
		.post(&path, &json!({ "new_version": "12" }))
		.await?;

	let replacement = field(&answer, "replacement_room")?.try_into()?;

	Ok(replacement)
}
