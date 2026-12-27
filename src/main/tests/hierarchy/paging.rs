//! Tests a space of more rooms than one page holds.
//!
//! Such a space once listed too few rooms, and then an empty page.

use serde_json::{Value, json};
use tuwunel_core::{
	Result, err,
	itertools::Itertools,
	ruma::{OwnedRoomId, RoomId},
};
use tuwunel_database::Json as DbJson;

use super::{
	super::{cache_json, client::field, restricted::restricted},
	World, boot_world, names, page, public, rooms, space, token_of,
};

const RESTRICTED: usize = 11;

/// All of a space's rooms are listed once each, over two pages.
///
/// The space holds eleven restricted rooms, a public one, and a room of another
/// server which this one has no short ID for. The reader is in the space only.
/// The pages stay the same with every stored summary expired before each, and from a page
/// token written out by hand in the format the server has always used.
#[test]
fn a_space_larger_than_one_page_lists_every_room() -> Result {
	boot_world("hierarchy-paging", async |world| {
		let space_id = world.owner.create_room(&space("space")).await?;

		world.reader.act(&space_id, "join").await?;

		// Its `order` puts the remote room on the first page.
		let remote = world
			.link_remote(&space_id, "remote", "a")
			.await?;

		let indices = 0..RESTRICTED;
		let expected = indices
			.map(|n| format!("restricted-{n:02}"))
			.chain(["public", "remote", "space"].map(ToOwned::to_owned))
			.sorted()
			.collect_vec();

		for name in expected
			.iter()
			.filter(|name| name.starts_with("restricted"))
		{
			let body = named(restricted(&space_id), name);

			world.child(&space_id, &body, name).await?;
		}

		world
			.child(&space_id, &public("public"), "b")
			.await?;

		let short_id = world
			.services
			.short
			.get_shortroomid(&remote)
			.await;

		assert!(short_id.is_err(), "the remote room had a short ID before it was listed");

		let warm = both_pages(world, &space_id, &[], &expected).await?;
		let [first, _] = both_pages(world, &space_id, &warm, &expected).await?;
		let token = token_of(world, &room_ids(&first)?).await?;

		rest(world, &space_id, &first, &token, &expected)
			.await
			.map(drop)
	})
}

fn named(mut body: Value, name: &str) -> Value {
	body["name"] = json!(name);
	body
}

/// Reads and checks both pages.
///
/// Before each of them the stored summary of every room in `stale` is expired.
#[tracing::instrument(level = "debug", skip_all)]
async fn both_pages(
	world: &World<'_>,
	space_id: &RoomId,
	stale: &[Value],
	expected: &[String],
) -> Result<[Value; 2]> {
	expire(world, stale).await?;

	let first = page(&world.reader, space_id, "").await?;

	assert_eq!(names(&first).len(), 10, "the first page: {first}");

	expire(world, stale).await?;

	let second = rest(world, space_id, &first, field(&first, "next_batch")?, expected).await?;

	Ok([first, second])
}

#[tracing::instrument(level = "debug", skip_all)]
async fn rest(
	world: &World<'_>,
	space_id: &RoomId,
	first: &Value,
	token: &str,
	expected: &[String],
) -> Result<Value> {
	let second = page(&world.reader, space_id, &format!("from={token}")).await?;
	let listed = names(first)
		.into_iter()
		.chain(names(&second))
		.sorted()
		.collect_vec();

	assert_eq!(listed, expected, "both pages together");
	assert!(second.get("next_batch").is_none(), "the last page: {second}");

	Ok(second)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn expire(world: &World<'_>, pages: &[Value]) -> Result {
	for room_id in pages.iter().map(room_ids).flatten_ok() {
		let room_id = room_id?;
		let stored = cache_json(world.services, &room_id)
			.await?
			.ok_or_else(|| err!("no stored summary of {room_id}"))?;

		world.services.db["roomid_spacehierarchy"].raw_put(&room_id, DbJson(expired(stored)));
	}

	Ok(())
}

fn expired(mut stored: Value) -> Value {
	stored["expires"] = json!({ "secs_since_epoch": 0, "nanos_since_epoch": 0 });
	stored
}

fn room_ids(page: &Value) -> Result<Vec<OwnedRoomId>> {
	rooms(page)
		.map(|room| Ok(field(room, "room_id")?.try_into()?))
		.collect()
}
