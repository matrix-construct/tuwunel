//! The users, rooms and dated events of the tests of bundled aggregations.
//!
//! A binary declaring it also declares the client harness with its account and
//! membership modules, and the timeline module.

use futures::{StreamExt, TryStreamExt};
use serde_json::{Value, json, value::to_raw_value};
use tuwunel_core::{
	Result,
	ruma::{
		EventId, MilliSecondsSinceUnixEpoch, OwnedEventId, OwnedRoomId, OwnedUserId, RoomId, UInt,
	},
	utils::IterStream,
};
use tuwunel_matrix::pdu::PduBuilder;
use tuwunel_service::Services;

use super::{client::Client, timeline::append_pdu};

/// The timestamp the events of a room are offset from.
///
/// Each gets its own offset from it, since two events written by the
/// clock can share a millisecond and pass for a tie.
const EPOCH: u64 = 1_700_000_000_000;

/// The users of every test room, each on its own device.
///
/// The writer creates the rooms and the other three join them.
pub(crate) struct Cast<'a> {
	/// Creates every room and writes the originals.
	pub(crate) writer: (OwnedUserId, Client<'a>),

	/// Another member, who writes no original.
	pub(crate) other: (OwnedUserId, Client<'a>),

	/// A member who only reads.
	pub(crate) reader: (OwnedUserId, Client<'a>),

	/// A member who leaves before the last events.
	pub(crate) leaver: (OwnedUserId, Client<'a>),
}

/// An event to write.
///
/// `at` is its offset in milliseconds from [`EPOCH`].
pub(crate) struct Written<'a> {
	pub(crate) kind: &'a str,
	pub(crate) state_key: Option<&'a str>,
	pub(crate) at: u64,
	pub(crate) content: Value,
}

impl Cast<'_> {
	#[tracing::instrument(level = "debug", skip_all)]
	pub(crate) async fn room(&self) -> Result<OwnedRoomId> {
		// Members may send state, so any of them can relate a state event.
		let open_state = json!({
			"preset": "public_chat",
			"power_level_content_override": { "state_default": 0 },
		});

		let room = self.writer.1.create_room(&open_state).await?;

		[&self.other, &self.reader, &self.leaver]
			.into_iter()
			.stream()
			.map(Ok)
			.try_for_each(async |(_, client)| client.act(&room, "join").await)
			.await?;

		Ok(room)
	}
}

/// Writes an event into a room as one user, at the time it names.
///
/// It goes through the timeline service, since a client can choose neither the
/// timestamp nor a state key on a message.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn write(
	(user_id, client): &(OwnedUserId, Client<'_>),
	room: &RoomId,
	Written { kind, state_key, at: offset, content }: Written<'_>,
) -> Result<OwnedEventId> {
	let builder = PduBuilder {
		event_type: kind.into(),
		content: to_raw_value(&content)?.into(),
		state_key: state_key.map(Into::into),
		timestamp: Some(at(offset)),
		..PduBuilder::default()
	};

	append_pdu(client.services, user_id, room, builder).await
}

/// Makes the state an event was sent under unreadable.
///
/// The event's row in the snapshot index keeps a value too short to decode.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn damage_snapshot(services: &Services, event_id: &EventId) -> Result {
	let shorteventid = services.short.get_shorteventid(event_id).await?;

	services.db["shorteventid_shortstatehash"].insert(&shorteventid.to_be_bytes(), [0xFF_u8]);

	Ok(())
}

fn at(offset: u64) -> MilliSecondsSinceUnixEpoch {
	let millis = EPOCH.saturating_add(offset);

	MilliSecondsSinceUnixEpoch(UInt::new_saturating(millis))
}

pub(crate) fn text(at: u64, body: &str) -> Written<'static> {
	message(at, json!({ "msgtype": "m.text", "body": body }))
}

pub(crate) fn reply(at: u64, body: &str, root: &EventId) -> Written<'static> {
	let content = json!({
		"msgtype": "m.text",
		"body": body,
		"m.relates_to": { "rel_type": "m.thread", "event_id": root },
	});

	message(at, content)
}

pub(crate) fn message(at: u64, content: Value) -> Written<'static> {
	Written {
		kind: "m.room.message",
		state_key: None,
		at,
		content,
	}
}
