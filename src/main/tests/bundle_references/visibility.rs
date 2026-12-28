//! Tests of which references one requester may see.
//!
//! The ignore list and the room's history visibility each hide some, and a
//! hidden one leaves the rest of the list in place.

use serde_json::{json, value::to_raw_value};
use tuwunel_core::{
	Result,
	ruma::{EventId, RoomId},
};
use tuwunel_matrix::{event::Sticky, pdu::PduBuilder};

use super::{
	cast::{Cast, Written, damage_snapshot, reply, text, write},
	chunk::{OWN, expect_references},
	client::{Client, accepted},
	reference, referenced,
	served::{Served, found},
	timeline::append_pdu,
};

const HOUR_MS: u64 = 3_600_000;

/// An ignored user's references are left out, whatever their type.
///
/// Their state event is still listed by `/relations`, where it is served as an
/// event of the room.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn ignored_sender(cast: &Cast<'_>) -> Result {
	let (room, parent) = referenced(cast, "referenced by two").await?;
	let (writer, other, reader) = (&cast.writer, &cast.other, &cast.reader.1);
	let shown = write(writer, &room, reference(2, &parent)).await?;
	let message = write(other, &room, reference(3, &parent)).await?;
	let custom = Written {
		kind: "org.example.custom",
		..reference(4, &parent)
	};

	let state = Written {
		kind: "org.example.state",
		state_key: Some(""),
		..reference(5, &parent)
	};

	let custom = write(other, &room, custom).await?;
	let state = write(other, &room, state).await?;

	reader
		.expect_listed(&room, &parent, &[&shown])
		.await?;

	writer
		.1
		.expect_listed(&room, &parent, &[&shown, &message, &custom, &state])
		.await?;

	let path = format!("rooms/{room}/relations/{parent}/m.reference");
	let relations = reader
		.get_url(&reader.client_url("v1/", &path))
		.await?;

	let relations = accepted(relations).await?;

	found("/relations", &relations["chunk"], &state).map(drop)
}

/// A former member keeps the references sent before they left, and a member
/// also gets the later one.
///
/// The left room's sync and `/event` agree on it.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn former_member(cast: &Cast<'_>) -> Result {
	let (room, parent) = referenced(cast, "departed").await?;
	let (writer, leaver) = (&cast.writer, &cast.leaver.1);
	let before = write(writer, &room, reference(2, &parent)).await?;

	leaver.act(&room, "leave").await?;

	let after = write(writer, &room, reference(3, &parent)).await?;
	let left = leaver.room_sync("leave", &room).await?;

	expect_references(&found("left sync", &left, &parent)?, OWN, &[&before]);

	leaver
		.expect_listed(&room, &parent, &[&before])
		.await?;

	cast.reader
		.1
		.expect_listed(&room, &parent, &[&before, &after])
		.await
}

/// A sticky event shown to a member who joined after it lists no reference that
/// member may not see, even when the event's own state cannot be read.
///
/// Stickiness grants the member the event alone. The reference is not sticky, so
/// the `joined` history before their join hides it.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn sticky_parent(cast: &Cast<'_>) -> Result {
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

	let parent = append_pdu(services, writer_id, &room, sticky).await?;
	let referring = write(&cast.writer, &room, reference(1, &parent)).await?;

	reader.act(&room, "join").await?;

	writer
		.expect_listed(&room, &parent, &[&referring])
		.await?;

	reader.expect_listed(&room, &parent, &[]).await?;

	damage_snapshot(services, &parent).await?;

	reader.expect_listed(&room, &parent, &[]).await
}

/// The thread list serves an ignored user's root redacted, with the references
/// its reader may see.
///
/// Redacting the root for one reader takes no reference off it, as a real
/// redaction takes none.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn ignored_root(cast: &Cast<'_>) -> Result {
	let room = cast.room().await?;
	let (writer, other) = (&cast.writer, &cast.other);
	let root = write(other, &room, text(1, "ignored root")).await?;

	write(writer, &room, reply(2, "shown reply", &root)).await?;

	let shown = write(writer, &room, reference(3, &root)).await?;
	let ignored = write(other, &room, reference(4, &root)).await?;
	let served = listed_root(&cast.reader.1, &room, &root).await?;

	assert_eq!(served.1["content"], json!({}), "the root is redacted: {}", served.1);
	expect_references(&served, OWN, &[&shown]);

	let served = listed_root(&writer.1, &room, &root).await?;

	expect_references(&served, OWN, &[&shown, &ignored]);

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn listed_root(client: &Client<'_>, room: &RoomId, root: &EventId) -> Result<Served> {
	let threads = client.threads(room, 10, None).await?;

	found("/threads", &threads["chunk"], root)
}
