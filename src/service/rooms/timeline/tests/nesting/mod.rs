//! Nesting never makes an event unsendable or its stored row unreadable.
//!
//! A local event nests no deeper than a transaction to other servers can carry.
//! A stored row nests its own event's content one container deeper, and the
//! content it copies from another event two to five deeper, so those copies are
//! cut where the row could no longer be parsed.

use futures::StreamExt;
use ruma::{EventId, OwnedEventId, RoomId, api::error::ErrorKind, event_id, room_id, serde::Raw};
use serde_json::{Value, from_value, json, to_value};
use tuwunel_core::{Result, config::Figment};
use tuwunel_matrix::{
	event::Event,
	pdu::{PduBuilder, PduEvent},
};

use super::{
	at_write::{text, thread_relation, threaded},
	redaction::joined,
	thread_summary,
};
use crate::{
	Services,
	rooms::timeline::RoomMutexGuard,
	test_utils::{
		Redaction, alice, fixture, invite_only, nested, pdu_json, redact, send, with_field,
	},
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

/// A thread root stays readable whatever its newest reply nests.
///
/// The root's copy of that reply sits four containers deeper than the reply's
/// content, so an accepted reply could make the root's row unreadable. The
/// thread then takes no other reply, and its root no redaction.
#[tokio::test]
async fn a_deep_reply_leaves_its_root_readable() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!nesting:localhost");
	let state_lock = services.state.mutex.lock(room).await;
	let root = opened(services, room, "root", &state_lock).await?;
	let relation = to_value(thread_relation(&root))?;
	let deep = with_field(nested(123), "m.relates_to", relation);
	let deep = send(services, room, alice(), deep, &state_lock).await?;
	let latest = thread_summary(services, &root).await?;

	send(services, room, alice(), threaded(&root, "plain"), &state_lock).await?;

	let summary = thread_summary(services, &root).await?;
	let redaction = Redaction {
		room,
		sender: alice(),
		target: &root,
		content: json!({ "redacts": root }),
	};

	redact(services, redaction, &state_lock).await?;

	assert_eq!(latest["latest_event"]["event_id"], json!(deep));
	assert_eq!(summary["count"], 2, "both replies counted");
	assert_redacted(services, &root).await
}

/// State replacing content as deep as a remote event may carry is accepted,
/// evaluated for push and read back.
///
/// The replaced row, itself rewritten with unsigned data past the limit, reads
/// back too.
#[tokio::test]
async fn replacing_deep_state_leaves_the_row_readable() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!nesting:localhost");

	joined(services, room).await?;

	let state_lock = services.state.mutex.lock(room).await;
	let deep = set(services, room, json!({}), &state_lock).await?;
	let pdu_id = services.timeline.get_pdu_id(&deep).await?;
	let pdu = to_value(services.timeline.get_pdu_json(&deep).await?)?;
	let pdu = with_field(pdu, "content", nested(126));
	let pdu = from_value(with_field(pdu, "unsigned", nested(127)))?;

	services
		.timeline
		.replace_pdu(&pdu_id, &pdu)
		.await?;

	readable(services, &deep).await?;

	let replacing = set(services, room, json!({}), &state_lock).await?;

	readable(services, &replacing).await
}

/// An event redacted by a redaction as deep as a remote one may be is read
/// back redacted.
///
/// The event keeps the redaction in its unsigned data, which nests the
/// redaction's content two containers deeper.
#[tokio::test]
async fn a_deep_redaction_leaves_its_target_readable() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!nesting:localhost");
	let state_lock = services.state.mutex.lock(room).await;
	let target = opened(services, room, "target", &state_lock).await?;
	let content = with_field(nested(126), "redacts", json!(target));
	let reason = event_id!("$redaction:remote.test");
	let reason = pdu_json(reason, room, alice(), "m.room.redaction", &content);
	let reason: PduEvent = from_value(reason)?;
	let shortroomid = services.short.get_shortroomid(room).await?;
	let staging = &mut services.obligations.staging(None);

	services
		.timeline
		.redact_pdu(&target, &reason, shortroomid, &state_lock, staging)
		.await?;

	readable(services, &target).await?;

	assert_redacted(services, &target).await
}

// Opens an invite-only room of `alice`'s and sends its first message.
async fn opened(
	services: &Services,
	room: &RoomId,
	body: &str,
	state_lock: &RoomMutexGuard,
) -> Result<OwnedEventId> {
	invite_only(services, room, alice(), state_lock).await?;
	send(services, room, alice(), text(body), state_lock).await
}

async fn assert_redacted(services: &Services, event_id: &EventId) -> Result {
	let pdu = services.timeline.get_pdu(event_id).await?;

	assert!(pdu.is_redacted(), "{event_id} not redacted");

	Ok(())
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
