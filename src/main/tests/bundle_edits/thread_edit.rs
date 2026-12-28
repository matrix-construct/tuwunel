//! The edit of a thread's latest reply, bundled inside the root's summary.
//!
//! The root itself has no edit here, so one bundled on it is the reply's, folded
//! in at the wrong place.

use tuwunel_core::Result;

use super::{
	Cast,
	client::accepted,
	edit,
	paths::{LATEST_EDIT, OWN_EDIT, expect_edit},
	reply,
	served::found,
	text, write,
};

/// The latest reply carries its own newest valid edit wherever the root is
/// served, and on the reply itself.
///
/// Another member's later edit of the reply does not count. `/relations` lists
/// the reply as an event of its own, so the edit is bundled on it directly there.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn latest_reply(cast: &Cast<'_>) -> Result {
	let room = cast.room().await?;
	let (writer, reader) = (&cast.writer, &cast.reader.1);
	let root = write(writer, &room, text(1, "rooted")).await?;
	let latest = write(writer, &room, reply(2, "latest", &root)).await?;
	let edited = write(writer, &room, edit(3, &latest)).await?;

	write(&cast.other, &room, edit(4, &latest)).await?;

	reader
		.expect_everywhere(&room, (&root, "rooted"), LATEST_EDIT, Some(&edited))
		.await?;

	reader
		.expect_everywhere(&room, (&root, "rooted"), OWN_EDIT, None)
		.await?;

	let path = format!("rooms/{room}/relations/{root}/m.thread");
	let relations = reader
		.get_url(&reader.client_url("v1/", &path))
		.await?;

	let relations = accepted(relations).await?;
	let edit = reader.single(&room, &edited).await?;

	expect_edit(&found("/relations", &relations["chunk"], &latest)?, OWN_EDIT, Some(&edit));

	Ok(())
}
