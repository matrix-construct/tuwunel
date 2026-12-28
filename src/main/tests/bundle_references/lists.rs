//! What one event's list of references holds.
//!
//! Which of them one requester may see is tested beside this.

use futures::{StreamExt, TryStreamExt, stream::iter};
use serde_json::json;
use tuwunel_core::{Result, ruma::OwnedEventId};

use super::{
	LIMIT,
	cast::{Cast, Written, reply, text, write},
	chunk::{OWN, expect_references},
	reference, referenced,
	served::{found, limited},
};

/// Every reference is listed, by timestamp, up to the search limit; one more
/// and there is no list.
///
/// The extra reference counts even though the reader may not see it. References
/// arrive newest first, so a list in order of arrival fails too.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn complete(cast: &Cast<'_>) -> Result {
	let (room, parent) = referenced(cast, "referenced").await?;
	let (writer, reader) = (&cast.writer, &cast.reader.1);
	let listed: Vec<OwnedEventId> = iter((0..LIMIT).rev())
		.then(async |at| write(writer, &room, reference(at.saturating_add(2), &parent)).await)
		.try_collect()
		.await?;

	let listed: Vec<_> = listed.iter().rev().collect();

	reader
		.expect_listed(&room, &parent, &listed)
		.await?;

	let past = write(&cast.other, &room, reference(500, &parent)).await?;

	reader.expect_listed(&room, &parent, &[]).await?;

	writer
		.1
		.expect_listed(&room, &parent, &[])
		.await?;

	cast.other
		.1
		.redact(&room, &past, "redact-past")
		.await?;

	reader
		.expect_listed(&room, &parent, &listed)
		.await
}

/// Every endpoint that serves an event serves its references with it, but for a
/// sync section that holds them as events of their own.
///
/// The parent roots a thread, which puts it on the thread list as well.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn everywhere(cast: &Cast<'_>) -> Result {
	let room = cast.room().await?;
	let (writer, reader) = (&cast.writer, &cast.reader.1);
	let since = reader.position().await?;
	let parent = write(writer, &room, text(1, "ubiquitous")).await?;

	write(writer, &room, reply(2, "threaded", &parent)).await?;

	let referring = write(writer, &room, reference(3, &parent)).await?;

	for served in reader
		.everywhere(&room, &parent, "ubiquitous")
		.await?
	{
		expect_references(&served, OWN, &[&referring]);
	}

	for (path, timeline) in reader.synced(&room, 50, Some(&since)).await? {
		let events = &timeline["events"];

		assert!(!limited(&timeline), "{path}: nothing was left out: {timeline}");
		found(path, events, &referring)?;
		expect_references(&found(path, events, &parent)?, OWN, &[]);
	}

	Ok(())
}

/// A redacted reference leaves the list, and a redacted parent keeps the rest.
///
/// The rest is filtered for each requester as before.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn redactions(cast: &Cast<'_>) -> Result {
	let (room, parent) = referenced(cast, "redactable").await?;
	let (writer, reader) = (&cast.writer.1, &cast.reader.1);
	let redacted = write(&cast.writer, &room, reference(2, &parent)).await?;
	let kept = write(&cast.writer, &room, reference(3, &parent)).await?;
	let ignored = write(&cast.other, &room, reference(4, &parent)).await?;

	writer
		.redact(&room, &redacted, "redact-child")
		.await?;

	reader
		.expect_listed(&room, &parent, &[&kept])
		.await?;

	writer
		.redact(&room, &parent, "redact-parent")
		.await?;

	let served = reader.single(&room, &parent).await?;

	assert_eq!(served["content"], json!({}), "the parent is redacted: {served}");

	reader
		.expect_listed(&room, &parent, &[&kept])
		.await?;

	writer
		.expect_listed(&room, &parent, &[&kept, &ignored])
		.await
}

/// A state event carries no list.
///
/// The text leaves aggregations off state events altogether.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn state_parent(cast: &Cast<'_>) -> Result {
	let room = cast.room().await?;
	let writer = &cast.writer;
	let topic = Written {
		kind: "m.room.topic",
		state_key: Some(""),
		at: 1,
		content: json!({ "topic": "referenced" }),
	};

	let topic = write(writer, &room, topic).await?;

	write(writer, &room, reference(2, &topic)).await?;

	cast.reader
		.1
		.expect_listed(&room, &topic, &[])
		.await
}
