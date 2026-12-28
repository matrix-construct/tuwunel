//! The rules an edit and its original have to meet.
//!
//! Every edit that breaks a rule is newer than a valid one, so counting it shows
//! as the wrong edit.

use serde_json::json;
use tuwunel_core::{
	Result,
	ruma::{EventId, OwnedEventId, RoomId},
};

use super::{
	Cast, LIMIT, Written, edit, message,
	paths::{LATEST_EDIT, OWN_EDIT, expect_edit},
	reply,
	served::found,
	text, write,
};

/// Edits that break one rule each are passed over for the newest valid one, as
/// far back as the search limit reaches.
///
/// One original has its valid edit in the last row the limit allows, the other
/// one row past it.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn invalid_edits(cast: &Cast<'_>) -> Result {
	let room = cast.room().await?;
	let writer = &cast.writer;
	let near = write(writer, &room, text(1, "nearest")).await?;
	let far = write(writer, &room, text(2, "farthest")).await?;

	write(writer, &room, reply(3, "near reply", &near)).await?;
	write(writer, &room, reply(4, "far reply", &far)).await?;

	let valid = write(writer, &room, edit(10, &near)).await?;

	invalid(cast, &room, &near).await?;

	let reader = &cast.reader.1;

	reader
		.expect_everywhere(&room, (&near, "nearest"), OWN_EDIT, Some(&valid))
		.await?;

	reader
		.expect_everywhere(&room, (&near, "nearest"), LATEST_EDIT, None)
		.await?;

	write(writer, &room, edit(10, &far)).await?;
	invalid(cast, &room, &far).await?;
	write(&cast.other, &room, edit(30, &far)).await?;

	reader
		.expect_everywhere(&room, (&far, "farthest"), OWN_EDIT, None)
		.await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn invalid(cast: &Cast<'_>, room: &RoomId, target: &EventId) -> Result {
	let writer = &cast.writer;
	let nulled = json!({
		"msgtype": "m.text",
		"body": "* edited",
		"m.new_content": null,
		"m.relates_to": { "rel_type": "m.replace", "event_id": target },
	});

	let missing = json!({
		"msgtype": "m.text",
		"body": "* edited",
		"m.relates_to": { "rel_type": "m.replace", "event_id": target },
	});

	let state = Written {
		state_key: Some("edit"),
		..edit(22, target)
	};

	let sticker = Written { kind: "m.sticker", ..edit(21, target) };

	write(&cast.other, room, edit(20, target)).await?;
	write(writer, room, sticker).await?;
	write(writer, room, state).await?;
	write(writer, room, message(23, missing)).await?;
	write(writer, room, message(24, nulled)).await?;

	assert_eq!(LIMIT, 6, "five invalid edits leave room for one");

	Ok(())
}

/// The new content of an encrypted edit is in its ciphertext, so its absence
/// outside does not count against it.
///
/// The relation stays in clear text, which is how the server finds the edit.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn encrypted(cast: &Cast<'_>) -> Result {
	let room = cast.room().await?;
	let sealed = |at, relates_to: Option<&OwnedEventId>| {
		let mut content = json!({
			"algorithm": "m.megolm.v1.aes-sha2",
			"ciphertext": "AwgAEnACgAkLmt6qF84IK",
			"session_id": "session",
		});

		if let Some(target) = relates_to {
			content["m.relates_to"] = json!({ "rel_type": "m.replace", "event_id": target });
		}

		Written {
			kind: "m.room.encrypted",
			state_key: None,
			at,
			content,
		}
	};

	let original = write(&cast.writer, &room, sealed(1, None)).await?;
	let edited = write(&cast.writer, &room, sealed(2, Some(&original))).await?;
	let reader = &cast.reader.1;

	reader
		.expect_on_event(&room, &original, Some(&edited))
		.await?;

	let edit = reader.single(&room, &edited).await?;
	let messages = reader.messages(&room).await?;

	expect_edit(&found("/messages", &messages["chunk"], &original)?, OWN_EDIT, Some(&edit));

	Ok(())
}

/// An edit and a state event are no originals: an edit of either is bundled
/// nowhere, and an edited edit still counts for its own original.
///
/// The edit of the topic is no state event itself, so only the original's own
/// state key rules it out.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn originals(cast: &Cast<'_>) -> Result {
	let room = cast.room().await?;
	let writer = &cast.writer;
	let original = write(writer, &room, text(1, "original")).await?;
	let first = write(writer, &room, edit(2, &original)).await?;

	write(writer, &room, edit(3, &first)).await?;

	let topic = Written {
		kind: "m.room.topic",
		state_key: Some(""),
		at: 4,
		content: json!({ "topic": "state" }),
	};

	let topic = write(writer, &room, topic).await?;
	let retopic = Written { kind: "m.room.topic", ..edit(5, &topic) };

	write(writer, &room, retopic).await?;

	let reader = &cast.reader.1;

	reader
		.expect_on_event(&room, &original, Some(&first))
		.await?;

	reader
		.expect_on_event(&room, &first, None)
		.await?;

	reader.expect_on_event(&room, &topic, None).await
}
