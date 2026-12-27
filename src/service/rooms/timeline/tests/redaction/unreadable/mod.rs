//! Checks that a redaction is stored, returns the read's error and writes
//! nothing to its target when it fails to read the target's PDU ID, or to
//! check whether the target's original is saved.

use std::{pin::Pin, task::Waker};

use ruma::{OwnedEventId, RoomId, events::TimelineEventType, room_id};
use serde_json::{Value, json};
use tuwunel_core::{Result, config::Figment};
use tuwunel_database::serialize_to_vec;
use tuwunel_matrix::pdu::RawPduId;

use super::{RoomMutexGuard, count, joined, pdu_id, readable, redaction, stored, text, token};
use crate::{
	Services,
	rooms::pdu_metadata::typed_relations::{Tag, key},
	test_utils::{alice, bob, failed_read, fixture, poll_once, redact, send},
};

/// A redaction's target: a reference to a root, mentioning a member, indexed.
struct Target {
	event_id: OwnedEventId,
	pdu_id: RawPduId,
	typed: Vec<u8>,
	token: Vec<u8>,
	marker: Vec<u8>,
	counter: Vec<u8>,
}

/// The state of a target that a redaction writes: its row, its typed relation
/// and search rows, its saved original, its withheld redaction marker and the
/// member's count.
#[derive(Debug, PartialEq)]
struct TargetState {
	row: Value,
	typed: bool,
	token: bool,
	original: bool,
	marked: bool,
	count: u64,
}

/// A redaction whose read of its target's PDU ID fails is stored, returns the
/// read's error, and writes nothing to its target.
///
/// The failed read says nothing of whether the target is stored, so it is not
/// marked as a redaction waiting for an event that has yet to arrive.
#[tokio::test]
async fn a_redaction_over_a_failed_target_read_writes_nothing_to_it() -> Result {
	fails_and_writes_nothing(room_id!("!unread:localhost"), |services| {
		services.timeline.redaction_target.fail();
	})
	.await
}

/// A redaction whose check for its target's saved original fails is stored,
/// returns the read's error, and writes nothing to its target.
///
/// Going on as if nothing were due to be saved would lose the original. Only a
/// first redaction makes the check, since a redacted row is no original.
#[tokio::test]
async fn a_redaction_over_a_failed_retention_check_writes_nothing_to_it() -> Result {
	fails_and_writes_nothing(room_id!("!retained:localhost"), |services| {
		services.retention.saved_original.fail();
	})
	.await
}

/// Checks that a failed read leaves a redaction's target unchanged.
///
/// The target stays unredacted and indexed, its member's count unrefunded and
/// its original unsaved.
#[tracing::instrument(level = "debug", skip_all)]
async fn fails_and_writes_nothing(room: &RoomId, fail: impl FnOnce(&Services)) -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	joined(services, room).await?;

	let state_lock = services.state.mutex.lock(room).await;
	let target = referenced(services, room, &state_lock).await?;
	let before = target_state(services, &target)?;
	let mut writes = watch_writes(services, &target);

	fail(services);

	let error = redact(services, redaction(room, alice(), &target.event_id), &state_lock)
		.await
		.expect_err("the redaction must return the read's error");

	let latest = services.timeline.latest_pdu_in_room(room).await?;
	let after = target_state(services, &target)?;

	assert_eq!(error.to_string(), failed_read().to_string(), "the read's error");
	assert_eq!(latest.kind, TimelineEventType::RoomRedaction, "after the redaction is stored");
	assert!(before.typed && before.token, "the target was indexed");
	assert!(
		before.count > 0 && !before.original && !before.marked,
		"counted, unsaved, unmarked"
	);
	assert_eq!(after, before, "nothing is written to it");
	assert_eq!(written(&mut writes), [false; 4], "nor its row, original, marker or an expiry");

	Ok(())
}

async fn referenced(
	services: &Services,
	room: &RoomId,
	state_lock: &RoomMutexGuard,
) -> Result<Target> {
	let root = send(services, room, alice(), text("root"), state_lock).await?;
	let content = json!({
		"msgtype": "m.text",
		"body": "zebra",
		"m.mentions": { "user_ids": [bob()] },
		"m.relates_to": { "rel_type": "m.reference", "event_id": root },
	});

	let event_id = send(services, room, alice(), content, state_lock).await?;
	let root_id = pdu_id(services, &root).await?;
	let target_id = pdu_id(services, &event_id).await?;
	let ts: u64 = services
		.timeline
		.get_pdu(&event_id)
		.await?
		.origin_server_ts
		.into();

	let shortroomid = u64::from_be_bytes(target_id.shortroomid());
	let typed = key(shortroomid, root_id.pdu_count(), Tag::Reference, ts, target_id.pdu_count());
	let token = token(target_id, "zebra");
	let marker = serialize_to_vec((shortroomid, &event_id, 1_u8))?;
	let counter = serialize_to_vec((bob(), room))?;

	// The search runner indexes an event after its write.
	services.db["tokenids"].insert(&token, []);

	Ok(Target {
		event_id,
		pdu_id: target_id,
		typed: typed.to_vec(),
		token,
		marker,
		counter,
	})
}

fn target_state(services: &Services, target: &Target) -> Result<TargetState> {
	let row = stored(services, target.pdu_id)?;

	Ok(TargetState {
		row,
		typed: readable(services, "relatesto_typed", &target.typed),
		token: readable(services, "tokenids", &target.token),
		original: readable(services, "eventid_originalpdu", target.event_id.as_bytes()),
		marked: readable(services, "roomid_softfailedsticky", &target.marker),
		count: count(services, &target.counter),
	})
}

/// Subscribes to writes of the target's row, its saved original, its withheld
/// redaction marker and any original's expiry.
///
/// A write any of them sees resolves its future, so an identical rewrite shows
/// too. Expiry rows lead with their time, so the whole map is watched.
fn watch_writes<'a>(
	services: &'a Services,
	target: &'a Target,
) -> [Pin<Box<impl Future<Output = ()> + Send + 'a>>; 4] {
	let mut writes = [
		services.db["pduid_pdu"].watch_raw_prefix_once(target.pdu_id.as_bytes()),
		services.db["eventid_originalpdu"].watch_raw_prefix_once(target.event_id.as_bytes()),
		services.db["roomid_softfailedsticky"].watch_raw_prefix_once(target.marker.as_slice()),
		services.db["timeredacted_eventid"].watch_raw_prefix_once(&[][..]),
	]
	.map(Box::pin);

	assert_eq!(written(&mut writes), [false; 4], "nothing written before the redaction");

	writes
}

/// Reports which watched rows have been written since their subscriptions.
fn written<F: Future>(writes: &mut [Pin<Box<F>>; 4]) -> [bool; 4] {
	writes
		.each_mut()
		.map(|write| poll_once(write.as_mut(), Waker::noop()).is_ready())
}
