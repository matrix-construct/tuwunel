//! The references of a thread's latest reply, bundled inside the root's summary.
//!
//! The root has none of its own, so one listed on it is the reply's, folded in
//! at the wrong place.

use serde_json::json;
use tuwunel_core::Result;

use super::{
	cast::{Cast, message, reply, text, write},
	chunk::{LATEST, OWN, expect_references},
	client::accepted,
	reference,
	served::{found, limited},
};

const LATEST_EDIT: &str =
	"/unsigned/m.relations/m.thread/latest_event/unsigned/m.relations/m.replace";

/// The latest reply carries its own references wherever the root is served, and
/// on the reply itself, but for a sync section that is not limited.
///
/// The reply also has an edit, which stays out while its setting is off.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn latest_reply(cast: &Cast<'_>) -> Result {
	let room = cast.room().await?;
	let (writer, reader, leaver) = (&cast.writer, &cast.reader.1, &cast.leaver.1);
	let since = reader.position().await?;
	let root = write(writer, &room, text(1, "rooted")).await?;
	let latest = write(writer, &room, reply(2, "latest", &root)).await?;
	let shown = write(writer, &room, reference(3, &latest)).await?;
	let ignored = write(&cast.other, &room, reference(4, &latest)).await?;
	let edit = json!({
		"msgtype": "m.text",
		"body": "* edited",
		"m.new_content": { "msgtype": "m.text", "body": "edited" },
		"m.relates_to": { "rel_type": "m.replace", "event_id": latest },
	});

	write(writer, &room, message(5, edit)).await?;

	for (client, expected) in
		[(reader, [&shown].as_slice()), (&writer.1, [&shown, &ignored].as_slice())]
	{
		for served in client.everywhere(&room, &root, "rooted").await? {
			expect_references(&served, LATEST, expected);
			expect_references(&served, OWN, &[]);
			assert!(served.1.pointer(LATEST_EDIT).is_none(), "{}: an edit", served.0);
		}
	}

	for (path, timeline) in reader.synced(&room, 50, Some(&since)).await? {
		let served = found(path, &timeline["events"], &root)?;

		assert!(!limited(&timeline), "{path}: nothing was left out: {timeline}");
		expect_references(&served, LATEST, &[]);
	}

	let path = format!("rooms/{room}/relations/{root}/m.thread");
	let relations = reader
		.get_url(&reader.client_url("v1/", &path))
		.await?;

	let relations = accepted(relations).await?;

	expect_references(&found("/relations", &relations["chunk"], &latest)?, OWN, &[&shown]);

	leaver.act(&room, "leave").await?;

	let later = write(writer, &room, reference(6, &latest)).await?;
	let left = leaver.left_sync(&room).await?;
	let views = [
		("/event", leaver.single(&room, &root).await?),
		found("left sync", &left, &root)?,
	];

	for view in views {
		expect_references(&view, LATEST, &[&shown, &ignored]);
	}

	let member = ("/event", reader.single(&room, &root).await?);

	expect_references(&member, LATEST, &[&shown, &later]);

	Ok(())
}
