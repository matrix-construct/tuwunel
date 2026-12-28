//! The edits a sync section leaves to the client.
//!
//! A section that is not limited holds an event's edits as events of their own.
//! That a limited one bundles them is part of every case that asks all endpoints.

use serde_json::{Value, json};
use tuwunel_core::{
	Result,
	ruma::{EventId, OwnedEventId, RoomId},
};

use super::{
	Cast, edit,
	paths::{LATEST_EDIT, OWN_EDIT, expect_edit},
	reply,
	served::{found, limited},
	text, write,
};

const THREAD: &str = "/unsigned/m.relations/m.thread/latest_event";

const ALL: usize = 50;

struct Thread {
	root: OwnedEventId,
	latest: OwnedEventId,
	root_edit: OwnedEventId,
	latest_edit: OwnedEventId,
}

/// A section with every event since the client's position bundles no edit, on
/// the root or on its thread's latest reply, and keeps the thread's summary.
///
/// A resumed sync whose limit cuts an event off bundles both edits, and so does
/// every endpoint once the syncs are limited.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn complete(cast: &Cast<'_>) -> Result {
	let room = cast.room().await?;
	let reader = &cast.reader.1;
	let since = reader.position().await?;
	let before = write(&cast.writer, &room, text(0, "before")).await?;
	let thread = edited_thread(cast, &room, "sectioned").await?;

	for (path, timeline) in reader.synced(&room, ALL, Some(&since)).await? {
		expect_unbundled(path, &timeline, &thread)?;
	}

	// The thread and its two edits fill this window, so only `before` is cut.
	let short = reader
		.section("join", &room, 4, Some(&since))
		.await?;

	assert!(limited(&short), "/sync left no event out: {short}");
	assert!(found("/sync", &short["events"], &before).is_err(), "nothing was cut: {short}");
	expect_bundled(cast, &room, &short, &thread).await?;

	reader
		.expect_everywhere(&room, (&thread.root, "sectioned"), OWN_EDIT, Some(&thread.root_edit))
		.await?;

	reader
		.expect_everywhere(
			&room,
			(&thread.root, "sectioned"),
			LATEST_EDIT,
			Some(&thread.latest_edit),
		)
		.await
}

/// A room joined since the last sync is reported as limited though it fits, so
/// its events carry their edits.
///
/// The room's creation leads the timeline, so the join alone made it limited.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn just_joined(cast: &Cast<'_>) -> Result {
	let reader = &cast.reader.1;
	let since = reader.position().await?;
	let public = json!({ "preset": "public_chat" });
	let room = cast.writer.1.create_room(&public).await?;
	let thread = edited_thread(cast, &room, "unseen").await?;

	reader.act(&room, "join").await?;

	let timeline = reader
		.section("join", &room, ALL, Some(&since))
		.await?;

	let events = &timeline["events"];
	let created = events[0]["type"].as_str();

	assert!(limited(&timeline), "a room just joined: {timeline}");
	assert_eq!(created, Some("m.room.create"), "the room fits the limit: {timeline}");

	expect_bundled(cast, &room, &timeline, &thread).await
}

/// A left room's section that has all its events bundles no edit either.
///
/// Its limited form is part of the former member's case.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn left_complete(cast: &Cast<'_>) -> Result {
	let room = cast.room().await?;
	let leaver = &cast.leaver.1;
	let thread = edited_thread(cast, &room, "left").await?;

	leaver.act(&room, "leave").await?;

	let timeline = leaver.section("leave", &room, ALL, None).await?;

	expect_unbundled("left sync", &timeline, &thread)
}

/// Writes a thread to a room, then an edit of its root and one of its reply.
///
/// `body` is the root's text, which a search can find it by.
#[tracing::instrument(level = "debug", skip_all)]
async fn edited_thread(cast: &Cast<'_>, room: &RoomId, body: &str) -> Result<Thread> {
	let writer = &cast.writer;
	let root = write(writer, room, text(1, body)).await?;
	let latest = write(writer, room, reply(2, "latest", &root)).await?;
	let root_edit = write(writer, room, edit(3, &root)).await?;
	let latest_edit = write(writer, room, edit(4, &latest)).await?;

	Ok(Thread { root, latest, root_edit, latest_edit })
}

/// Fails unless a `/sync` timeline serves the reader the root with both edits.
#[tracing::instrument(level = "debug", skip_all)]
async fn expect_bundled(
	cast: &Cast<'_>,
	room: &RoomId,
	timeline: &Value,
	thread: &Thread,
) -> Result {
	let reader = &cast.reader.1;
	let root = found("/sync", &timeline["events"], &thread.root)?;
	let root_edit = reader.single(room, &thread.root_edit).await?;
	let latest_edit = reader.single(room, &thread.latest_edit).await?;

	expect_edit(&root, OWN_EDIT, Some(&root_edit));
	expect_edit(&root, LATEST_EDIT, Some(&latest_edit));

	Ok(())
}

/// Fails unless a timeline that is not limited holds both edits as events
/// alone.
///
/// The root must keep its thread summary, which no setting or section takes
/// away.
///
/// # Panics
///
/// When the timeline is limited, an edit is bundled, or the thread's summary is
/// missing.
fn expect_unbundled(path: &'static str, timeline: &Value, thread: &Thread) -> Result {
	let Thread { root, latest, root_edit, latest_edit } = thread;
	let event = |event_id: &EventId| found(path, &timeline["events"], event_id);

	assert!(!limited(timeline), "{path}: nothing was left out: {timeline}");
	event(root_edit)?;
	event(latest_edit)?;

	let root = event(root)?;
	let summary = root.1.pointer(THREAD);

	assert_eq!(
		summary.and_then(|reply| reply["event_id"].as_str()),
		Some(latest.as_str()),
		"{path}: the thread's summary: {}",
		root.1,
	);

	expect_edit(&root, OWN_EDIT, None);
	expect_edit(&root, LATEST_EDIT, None);
	expect_edit(&event(latest)?, OWN_EDIT, None);

	Ok(())
}
