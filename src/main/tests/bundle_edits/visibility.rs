//! Which edits one requester may see.
//!
//! History visibility passes over a hidden edit for an earlier one; an ignored or
//! erased sender's edit is left out with nothing in its place.

use serde_json::{json, to_value, value::to_raw_value};
use tuwunel_core::{
	Result,
	ruma::{EventId, OwnedEventId, RoomId, UserId},
	utils::OptionExt,
};
use tuwunel_matrix::{Requester, event::Sticky, pdu::PduBuilder};
use tuwunel_service::Services;

use super::{
	Cast, edit, edit_content,
	paths::{LATEST_EDIT, OWN_EDIT, expect_edit, found},
	reply, text,
	timeline::append_pdu,
	write,
};

const HOUR_MS: u64 = 3_600_000;

/// A former member keeps the edits made before leaving, on the event and on its
/// thread's latest reply, while a member gets the newer ones.
///
/// The former member's client showed those edits already, and the later ones were
/// sent after it lost access.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn former_member(cast: &Cast<'_>) -> Result {
	let room = cast.room().await?;
	let (writer, leaver, reader) = (&cast.writer, &cast.leaver.1, &cast.reader.1);
	let root = write(writer, &room, text(1, "departed")).await?;
	let latest = write(writer, &room, reply(2, "last seen", &root)).await?;
	let root_edit = write(writer, &room, edit(3, &root)).await?;
	let latest_edit = write(writer, &room, edit(4, &latest)).await?;

	leaver.act(&room, "leave").await?;

	let later_root_edit = write(writer, &room, edit(5, &root)).await?;
	let later_latest_edit = write(writer, &room, edit(6, &latest)).await?;
	let root_edit = leaver.single(&room, &root_edit).await?;
	let latest_edit = leaver.single(&room, &latest_edit).await?;
	let context = leaver.around(&room, &root).await?;
	let messages = leaver.messages(&room).await?;
	let left = leaver.room_sync("leave", &room).await?;

	let views = [
		("/event", leaver.single(&room, &root).await?),
		("/context", context),
		found("/messages", &messages["chunk"], &root)?,
		found("left sync", &left, &root)?,
	];

	for view in views {
		expect_edit(&view, OWN_EDIT, Some(&root_edit));
		expect_edit(&view, LATEST_EDIT, Some(&latest_edit));
	}

	reader
		.expect_everywhere(&room, (&root, "departed"), OWN_EDIT, Some(&later_root_edit))
		.await?;

	reader
		.expect_everywhere(&room, (&root, "departed"), LATEST_EDIT, Some(&later_latest_edit))
		.await
}

/// A sticky event shown to a member who joined after it carries no edit that
/// member may not see, even when the event's own state cannot be read.
///
/// Stickiness grants the member the event alone. The edit is not sticky, so the
/// `joined` history before their join hides it.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn sticky_original(cast: &Cast<'_>) -> Result {
	let (writer_id, writer) = &cast.writer;
	let (services, reader) = (writer.services, &cast.reader.1);
	let room = writer
		.create_room(&json!({ "preset": "public_chat" }))
		.await?;

	writer
		.set_history_visibility(&room, "joined")
		.await?;

	// Stickiness runs from the event's timestamp, so this one has the clock's.
	let sticky = PduBuilder {
		content: to_raw_value(&json!({ "msgtype": "m.text", "body": "sticky" }))?.into(),
		event_type: "m.room.message".into(),
		sticky: Some(Sticky { duration_ms: HOUR_MS }),
		..PduBuilder::default()
	};

	let original = append_pdu(services, writer_id, &room, sticky).await?;
	let edited = writer
		.put_event(
			&format!("rooms/{room}/send/m.room.message/sticky-edit"),
			&edit_content(&original),
		)
		.await?;

	reader.act(&room, "join").await?;

	writer
		.expect_on_event(&room, &original, Some(&edited))
		.await?;

	reader
		.expect_on_event(&room, &original, None)
		.await?;

	damage_snapshot(services, &original).await?;

	reader
		.expect_on_event(&room, &original, None)
		.await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn damage_snapshot(services: &Services, event_id: &EventId) -> Result {
	let shorteventid = services.short.get_shorteventid(event_id).await?;

	services.db["shorteventid_shortstatehash"].insert(&shorteventid.to_be_bytes(), [0xFF_u8]);

	Ok(())
}

/// An ignored user's edit is left out where their event is still bundled for.
///
/// The bundler is called directly, since whether an endpoint serves an ignored
/// user's event at all is that endpoint's own rule.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn ignored_sender(cast: &Cast<'_>) -> Result {
	let room = cast.room().await?;
	let (reader_id, reader) = &cast.reader;
	let original = write(&cast.other, &room, text(1, "ignored")).await?;
	let edited = write(&cast.other, &room, edit(2, &original)).await?;

	expect_bundler(cast, reader_id, &original, Some(&edited)).await?;

	reader
		.set_ignored(reader_id, &cast.other.0)
		.await?;

	expect_bundler(cast, reader_id, &original, None).await?;
	expect_bundler(cast, &cast.writer.0, &original, Some(&edited)).await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn expect_bundler(
	cast: &Cast<'_>,
	user_id: &UserId,
	original: &EventId,
	expected: Option<&OwnedEventId>,
) -> Result {
	let services = cast.reader.1.services;
	let requester = Requester { user_id, device_id: None };
	let pdu = services.timeline.get_pdu(original).await?;
	let bundled = services
		.pdu_metadata
		.bundle_aggregations(requester, pdu)
		.await;

	let bundled = to_value(bundled)?;
	let edit = bundled.pointer(OWN_EDIT);

	assert_eq!(
		edit.and_then(|edit| edit["event_id"].as_str()),
		expected.map(|edit| edit.as_str()),
		"the edit bundled for {user_id}",
	);

	Ok(())
}

/// An erased user's edit is left out for a requester who was not in the room
/// when it was sent.
///
/// The original stays whole for them, since they were in the room for it. The
/// edits made before they left do not stand in for the erased ones.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn erased_sender(cast: &Cast<'_>) -> Result {
	let room = cast.room().await?;
	let (writer_id, writer) = &cast.writer;
	let (leaver, reader) = (&cast.leaver.1, &cast.reader.1);

	writer
		.set_history_visibility(&room, "world_readable")
		.await?;

	let original = write(&cast.writer, &room, text(1, "erased")).await?;
	let latest = write(&cast.writer, &room, reply(2, "erased reply", &original)).await?;

	write(&cast.writer, &room, edit(3, &original)).await?;
	write(&cast.writer, &room, edit(4, &latest)).await?;
	leaver.act(&room, "leave").await?;

	let edited = write(&cast.writer, &room, edit(5, &original)).await?;
	let latest_edited = write(&cast.writer, &room, edit(6, &latest)).await?;

	expect_both(cast, &room, &original, [Some(&edited), Some(&latest_edited)]).await?;

	let erase = true;

	writer
		.services
		.deactivate
		.full_deactivate(writer_id, erase)
		.await?;

	expect_both(cast, &room, &original, [None, None]).await?;

	reader
		.expect_on_event(&room, &original, Some(&edited))
		.await
}

/// Fails unless the leaver's `/event` serves the root with both edits given.
///
/// The first is the root's own and the second its latest reply's; `None` asserts
/// that none is bundled there.
#[tracing::instrument(level = "debug", skip_all)]
async fn expect_both(
	cast: &Cast<'_>,
	room: &RoomId,
	root: &EventId,
	edits: [Option<&OwnedEventId>; 2],
) -> Result {
	let leaver = &cast.leaver.1;
	let event = leaver.single(room, root).await?;
	let served = ("/event", event);

	for (pointer, edit) in [OWN_EDIT, LATEST_EDIT].into_iter().zip(edits) {
		let edit = edit
			.map_async(|edit| leaver.single(room, edit))
			.await
			.transpose()?;

		expect_edit(&served, pointer, edit.as_ref());
	}

	Ok(())
}
