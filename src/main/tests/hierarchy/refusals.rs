//! Tests the refusal of a room the reader may not look at.
//!
//! This server decides while it is in the room. After it leaves, the servers
//! still there do.

use reqwest::StatusCode;
use tuwunel_core::{Result, ruma::room_id};

use super::{super::refused::refused, boot_world, listing, names, page, private};

/// A missing room, a private one and one the user is banned from read alike.
///
/// Each answers 403 with the same body, so none tells a stranger that a room
/// exists.
#[test]
fn a_room_out_of_reach_is_refused() -> Result {
	boot_world("hierarchy-refusals", async |world| {
		let unknown = room_id!("!unknown:localhost");
		let hidden = world
			.owner
			.create_room(&private("hidden"))
			.await?;

		let space_id = world.banned_space().await?;
		let forbidden = async |room_id| {
			let response = listing(&world.reader, room_id, "").await?;

			refused(response, StatusCode::FORBIDDEN, "M_FORBIDDEN").await
		};

		let missing = forbidden(unknown).await?;

		assert_eq!(forbidden(&hidden).await?, missing, "a private room");
		assert_eq!(forbidden(&space_id).await?, missing, "a room the reader is banned from");

		world
			.owner
			.act_on(&space_id, "unban", &world.reader_id)
			.await?;

		assert_eq!(names(&page(&world.reader, &space_id, "").await?), ["root"], "unbanned");

		Ok(())
	})
}

/// A ban counts only while this server is in the room.
///
/// Once its last member has left, an unban no longer reaches this server, so
/// the servers still in the room decide what they show.
#[test]
fn a_ban_ends_with_this_server_in_the_room() -> Result {
	boot_world("hierarchy-stale-ban", async |world| {
		let space_id = world.banned_space().await?;

		world.owner.act(&space_id, "leave").await?;

		// The room's ID names no server, so the one of a stored invite is asked.
		world.services.db["roomid_inviteviaservers"]
			.insert(space_id.as_bytes(), world.standin.name.as_bytes());

		let listed = page(&world.reader, &space_id, "").await?;

		assert_eq!(names(&listed), ["elsewhere"]);

		Ok(())
	})
}
