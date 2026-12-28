//! This server handles received redactions of events its own users cannot
//! redact.
//!
//! A server ACL is stripped, which shuts every server out. A create event is
//! kept whole, since other servers could not join the room through this one
//! without it, and the redaction is withheld from clients.

use ruma::{OwnedEventId, RoomId, RoomVersionId, room_id};
use serde_json::{Value as JsonValue, json};
use tuwunel_core::{Result, config::Figment, utils::result::NotFound};

use super::{
	SignedEvent, bob, message, opened,
	pending::{redacted_by, signed_opening},
	redaction, remote, stored,
};
use crate::{
	Services,
	test_utils::{
		fixture, readable, receive, remote_create, remote_key, remote_signed, timeline_room,
		timeline_room_of, with_field,
	},
};

/// Bob's redaction of his room's ACL applies.
///
/// The emptied ACL lets no server in, his own included, so his next message is
/// refused.
#[tokio::test]
async fn a_received_redaction_strips_a_server_acl() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!acl:remote.example");
	let (sign, [create, creator_join, public]) = signed_opening(services, room)?;
	let auth = [&create.0, &creator_join.0];
	let acl = sign(json!({
		"type": "m.room.server_acl",
		"state_key": "",
		"content": { "allow": ["*"], "deny": ["evil.example"] },
		"room_id": room,
		"sender": bob(),
		"origin_server_ts": 4,
		"depth": 4,
		"prev_events": [public.0],
		"auth_events": auth,
	}))?;

	let acl_id = acl.0.clone();
	let [strip, after] = redaction_and_next(&sign, room, &acl_id, &acl_id, &auth)?;
	let (strip_id, after_id) = (strip.0.clone(), after.0.clone());

	timeline_room(services, room, [create, creator_join, public, acl]).await?;
	receive(services, remote(), room, strip).await?;

	let accepted = services.timeline.get_pdu_id(&strip_id).await;

	assert!(accepted.is_ok(), "the redaction is in the timeline");
	assert_eq!(redacted_by(services, &acl_id).await?, strip_id.as_str(), "and recorded");
	assert_eq!(stored(services, &acl_id).await?["content"], json!({}), "the ACL is empty");

	receive(services, remote(), room, after)
		.await
		.expect_err("the emptied ACL allows no server");

	let accepted = services.timeline.get_pdu_id(&after_id).await;

	assert!(accepted.is_missing(), "nor its event");

	Ok(())
}

/// Bob's redaction of his room's create event is soft-failed.
///
/// It is no error, so his next message, which follows it, is accepted. In
/// version 10 a redacted create event would lose its room version.
#[tokio::test]
async fn a_received_redaction_of_the_create_event_is_withheld() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let server = remote();
	let key = remote_key(services, server)?;

	for (version, room) in [
		(RoomVersionId::V10, room_id!("!create10:remote.example")),
		(RoomVersionId::V11, room_id!("!create11:remote.example")),
	] {
		let sign = |event| remote_signed(server, &key, &version, event);

		create_redaction_is_withheld(services, &sign, room, &version).await?;
	}

	Ok(())
}

#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		%version,
	),
)]
async fn create_redaction_is_withheld<Sign>(
	services: &Services,
	sign: &Sign,
	room: &RoomId,
	version: &RoomVersionId,
) -> Result
where
	Sign: Fn(JsonValue) -> Result<SignedEvent> + Sync,
{
	let content = json!({ "creator": bob(), "room_version": version });
	let create = sign(with_field(remote_create(room, bob()), "content", content))?;
	let create_id = create.0.clone();
	let [creator_join, public] = opened(sign, room, &create_id)?;
	let auth = [&create_id, &creator_join.0];
	let [strip, after] = redaction_and_next(sign, room, &create_id, &public.0, &auth)?;
	let (strip_id, after_id) = (strip.0.clone(), after.0.clone());

	timeline_room_of(services, room, version, [create, creator_join, public]).await?;

	let before = stored(services, &create_id).await?;

	receive(services, remote(), room, strip).await?;

	let soft_failed = services
		.pdu_metadata
		.is_event_soft_failed(&strip_id)
		.await?;

	let accepted = services.timeline.get_pdu_id(&strip_id).await;
	let row = readable(services, "pendingredactions", (room, &create_id, &strip_id));

	assert!(soft_failed, "{version}: the redaction is withheld");
	assert!(accepted.is_missing(), "{version}: from the timeline");
	assert!(!row, "{version}: and does not wait");

	receive(services, remote(), room, after).await?;

	let accepted = services.timeline.get_pdu_id(&after_id).await;
	let after = stored(services, &create_id).await?;

	assert!(accepted.is_ok(), "{version}: the message is accepted");
	assert_eq!(after, before, "{version}: the create event is whole");

	Ok(())
}

fn redaction_and_next<Sign>(
	sign: &Sign,
	room: &RoomId,
	target: &OwnedEventId,
	prev: &OwnedEventId,
	auth: &[&OwnedEventId],
) -> Result<[SignedEvent; 2]>
where
	Sign: Fn(JsonValue) -> Result<SignedEvent>,
{
	// Versions before 11 read the target at the top level.
	let event = redaction(room, bob(), target, prev, auth, (5, 5));
	let redaction = sign(with_field(event, "redacts", json!(target)))?;
	let next = sign(message(room, bob(), &redaction.0, auth, (6, 6)))?;

	Ok([redaction, next])
}
