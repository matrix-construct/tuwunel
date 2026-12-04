//! A redaction and a purge remove an event's index rows, whichever side of
//! the runner they fall on.
//!
//! The tests park the runner at two points. When it parks before taking the
//! target's lock, it later reads the redacted event. When it parks holding the
//! lock, the redaction waits for it to commit, then removes its index rows.

use std::{iter::empty, pin::pin, time::Duration};

use ruma::{
	CanonicalJsonObject, EventId, RoomId, UserId, event_id,
	events::room::topic::RoomTopicEventContent, room_id, user_id,
};
use serde_json::{Value as JsonValue, from_value, json};
use tokio::time::timeout;
use tuwunel_core::{Result, config::Figment};
use tuwunel_matrix::{
	Event,
	pdu::{PduBuilder, PduEvent},
};

use super::{
	super::{
		normal,
		worker::{WAIT, outstanding, ran, reached_park, retired, with_worker},
	},
	SEEDED, indexed, seed_message, token, tokens, words,
};
use crate::{
	Services,
	rooms::timeline::RoomMutexGuard,
	test_utils::{Redaction, fixture, invite, pdu_json, phased_fixture, redact, send},
};

/// How long a redaction waiting on a lock must stay pending.
const PENDING: Duration = Duration::from_secs(1);

#[tokio::test]
async fn a_redaction_waits_for_a_run_holding_its_target() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, creator, state_lock) = &room(services).await?;
	let message = send(services, room, creator, words(), state_lock).await?;
	let commit = services.obligations.hooks.commit.lock().await;

	with_worker(services, async {
		reached_commit(services).await;

		let redaction = redact(services, redaction(room, creator, &message), state_lock);
		let mut redaction = pin!(redaction);

		assert!(
			timeout(PENDING, redaction.as_mut())
				.await
				.is_err(),
			"the redaction waits for the run's lock on its target"
		);

		drop(commit);
		redaction.await.expect("the redaction is stored");
		ran(services, 1).await;
	})
	.await;

	assert!(tokens(services).await?.is_empty(), "it removes the rows the run indexed");
	assert!(redacted(services, &message).await?, "and rewrites the message");

	Ok(())
}

/// Creates a room its creator holds, returning the room's state lock.
///
/// The room has no power levels, so its creator alone may redact others'
/// events.
async fn room(services: &Services) -> Result<(&'static RoomId, &'static UserId, RoomMutexGuard)> {
	let room = room_id!("!search:localhost");
	let creator = user_id!("@creator:localhost");

	invite(services, room, creator, user_id!("@member:localhost")).await?;

	let state_lock = services.state.mutex.lock(room).await;

	Ok((room, creator, state_lock))
}

/// Waits for a run to park under its locks, before its commit.
///
/// # Panics
///
/// When none does within [`WAIT`].
async fn reached_commit(services: &Services) {
	timeout(WAIT, services.obligations.hooks.committing.notified())
		.await
		.expect("a run reaches its commit in time");
}

fn redaction<'a>(room: &'a RoomId, sender: &'a UserId, target: &'a EventId) -> Redaction<'a> {
	Redaction {
		room,
		sender,
		target,
		content: redacts(target),
	}
}

fn redacts(target: &EventId) -> JsonValue { json!({"redacts": target}) }

async fn redacted(services: &Services, event_id: &EventId) -> Result<bool> {
	services
		.timeline
		.get_pdu(event_id)
		.await
		.map(|pdu| pdu.is_redacted())
}

#[tokio::test]
async fn a_run_behind_a_redaction_leaves_the_target_unindexed() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, creator, state_lock) = &room(services).await?;
	let message = send(services, room, creator, words(), state_lock).await?;
	let park = services.obligations.hooks.park.lock().await;

	with_worker(services, async {
		// The run has read the message before its lock, unredacted.
		reached_park(services).await;

		redact(services, redaction(room, creator, &message), state_lock)
			.await
			.expect("the redaction is stored");

		drop(park);
		ran(services, 1).await;
	})
	.await;

	assert!(tokens(services).await?.is_empty(), "the run reads the redacted row again");

	Ok(())
}

#[tokio::test]
async fn a_redaction_removes_its_targets_rows_when_retaining_it() -> Result {
	redaction_removes_rows(true).await
}

#[tokio::test]
async fn a_redaction_removes_its_targets_rows_when_not_retaining_it() -> Result {
	redaction_removes_rows(false).await
}

async fn redaction_removes_rows(retained: bool) -> Result {
	let config = Figment::new().merge(("rooms.redaction.save_unredacted_events", retained));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, creator, state_lock) = &room(services).await?;
	let message = send(services, room, creator, words(), state_lock).await?;
	let id = services.timeline.get_pdu_id(&message).await?;

	with_worker(services, ran(services, 1)).await;
	assert_eq!(tokens(services).await?, indexed(id), "the message is indexed");

	redact(services, redaction(room, creator, &message), state_lock).await?;
	assert!(tokens(services).await?.is_empty(), "its redaction removes its rows");

	Ok(())
}

#[tokio::test]
async fn a_redaction_removes_a_topics_rows() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, creator, state_lock) = &room(services).await?;
	let content = RoomTopicEventContent::new("Plain topic".to_owned());
	let topic = services
		.timeline
		.build_and_append_pdu(PduBuilder::state("", &content), creator, room, state_lock)
		.await?;

	let id = services.timeline.get_pdu_id(&topic).await?;

	with_worker(services, ran(services, 1)).await;
	assert_eq!(tokens(services).await?, [token(id, "plain"), token(id, "topic")]);

	redact(services, redaction(room, creator, &topic), state_lock).await?;
	assert!(tokens(services).await?.is_empty(), "the topic's rows go with its text");

	Ok(())
}

#[tokio::test]
async fn an_unauthorized_redaction_removes_nothing() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, creator, state_lock) = &room(services).await?;
	let message = send(services, room, creator, words(), state_lock).await?;
	let id = services.timeline.get_pdu_id(&message).await?;

	with_worker(services, ran(services, 1)).await;

	// Appended directly, so only the redaction's own effects check its sender.
	let redaction = pdu_json(
		event_id!("$unauthorized:localhost"),
		room,
		user_id!("@member:localhost"),
		"m.room.redaction",
		&redacts(&message),
	);

	let pdu: PduEvent = from_value(redaction.clone())?;
	let json: CanonicalJsonObject = from_value(redaction)?;

	services
		.timeline
		.append_pdu(&pdu, json, empty(), None, state_lock)
		.await?;

	assert_eq!(tokens(services).await?, indexed(id), "the message keeps its rows");
	assert!(!redacted(services, &message).await?, "and its content");

	Ok(())
}

#[tokio::test]
async fn a_redaction_of_a_missing_event_marks_it() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, creator, state_lock) = &room(services).await?;
	let missing = event_id!("$missing:localhost");
	let markers = &services.db["roomid_softfailedsticky"];
	let before = markers.count().await;

	redact(services, redaction(room, creator, missing), state_lock).await?;

	let after = markers.count().await;

	assert_eq!(after, before.saturating_add(1), "the missing event is marked redacted");

	Ok(())
}

#[tokio::test]
async fn a_purge_takes_its_events_rows_and_records() -> Result {
	let Some((phase, fixture)) = phased_fixture(2, |_| Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	if phase == 0 {
		let room = room_id!("!purged:localhost");
		let indexed = normal(SEEDED, retired(services));
		let pending = normal(SEEDED, retired(services));
		let kept = normal(SEEDED, retired(services));

		seed_message(services, room, indexed)?;
		seed_message(services, room, kept)?;
		with_worker(services, ran(services, 2)).await;
		seed_message(services, room, pending)?;

		let purged = services
			.timeline
			.purge_history(room, kept.pdu_count(), true)
			.await?;

		assert_eq!(purged, 2, "the indexed and the pending event are purged");
		assert_eq!(tokens(services).await?, [token(kept, "obligated")], "with their rows");
		assert!(outstanding(services).await?.is_empty(), "and the pending one's record");

		seed_message(services, room, normal(SEEDED, retired(services)))?;

		return services.db.engine.sync();
	}

	let records = outstanding(services).await?;
	let before = tokens(services).await?;
	let runs = with_worker(services, ran(services, 1)).await;

	assert_eq!(records.len(), 1, "a later record alone is outstanding");
	assert_eq!(runs, records, "so the runner finds nothing of the purged events");
	assert_eq!(
		tokens(services).await?,
		[before, vec![token(records[0], "obligated")]].concat(),
		"and indexes the later event beside the kept one"
	);

	Ok(())
}
