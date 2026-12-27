//! Tests that a room taken out of a space stays out.
//!
//! Clients take one out by redacting the child event, or by sending it again
//! without its `via` servers.

use serde_json::json;
use tuwunel_core::Result;

use super::{boot_world, names, page, public, space};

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
