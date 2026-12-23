//! A local event nests no deeper than a transaction to other servers can carry.
//!
//! A stored row nests its event's content one container deeper, and content it
//! copies from another event two or three deeper. The same limit keeps each of
//! those readable.

use futures::StreamExt;
use ruma::{EventId, OwnedEventId, RoomId, api::error::ErrorKind, room_id, serde::Raw};
use serde_json::{Value, from_value, json};
use tuwunel_core::{Result, config::Figment};
use tuwunel_matrix::pdu::PduBuilder;

use crate::{
	Services,
	rooms::timeline::RoomMutexGuard,
	test_utils::{Redaction, alice, fixture, invite_only, nested, redact, send},
};

/// A local event of 124 containers is stored and read back; one of 125 is
/// refused and leaves the room as it was.
///
/// Neither a state event replacing content that deep nor a redaction carrying
/// it makes a stored row unreadable.
#[tokio::test]
async fn bounded_at_creation() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!nesting:localhost");
	let state_lock = services.state.mutex.lock(room).await;

	invite_only(services, room, alice(), &state_lock).await?;

	let fits = send(services, room, alice(), nested(124), &state_lock).await?;
	let before = extremities(services, room).await;
	let refused = send(services, room, alice(), nested(125), &state_lock).await;
	let after = extremities(services, room).await;

	readable(services, &fits).await?;

	assert_eq!(refused.unwrap_err().kind(), ErrorKind::BadJson);
	assert_eq!(before, [fits], "the message is the frontier");
	assert_eq!(after, before, "the refused message moved the frontier");

	let deep = set(services, room, nested(124), &state_lock).await?;
	let replacing = set(services, room, json!({}), &state_lock).await?;

	readable(services, &deep).await?;
	readable(services, &replacing).await?;

	let redaction = Redaction {
		room,
		sender: alice(),
		target: &before[0],
		content: nested(124),
	};

	let redaction = redact(services, redaction, &state_lock).await?;

	readable(services, &redaction).await?;
	readable(services, &before[0]).await
}

async fn extremities(services: &Services, room: &RoomId) -> Vec<OwnedEventId> {
	services
		.state
		.get_forward_extremities(room)
		.map(ToOwned::to_owned)
		.collect()
		.await
}

async fn readable(services: &Services, event_id: &EventId) -> Result {
	services
		.timeline
		.get_pdu_json(event_id)
		.await
		.map(drop)
}

async fn set(
	services: &Services,
	room: &RoomId,
	content: Value,
	state_lock: &RoomMutexGuard,
) -> Result<OwnedEventId> {
	let builder = PduBuilder {
		event_type: "m.test".into(),
		state_key: Some("".into()),
		content: Raw::new(&from_value(content)?)?,
		..PduBuilder::default()
	};

	services
		.timeline
		.build_and_append_pdu(builder, alice(), room, state_lock)
		.await
}
