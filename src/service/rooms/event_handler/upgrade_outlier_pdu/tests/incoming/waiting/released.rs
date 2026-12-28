//! A waiting redaction follows its event into the timeline.
//!
//! No worker runs in a test, so each test releases the queued redactions itself.

use futures::future::{try_join, try_join3};
use ruma::room_id;
use serde_json::{json, to_value};
use tuwunel_core::{Result, config::Figment, utils::result::NotFound};

use super::{
	super::{
		backfill, carol,
		pending::{erin, redacted_by},
		remote, stored,
	},
	Early, early, pending, placed, redaction_of, soft_failed,
};
use crate::{
	rooms::timeline::Backfilled,
	test_utils::{fixture, receive, with_field},
};

/// Carol's redaction, received first, redacts Bob's message as it arrives and
/// then follows it into the timeline.
///
/// Its soft-fail marker goes, and the message's original stays the one saved as
/// the message arrived.
#[tokio::test]
async fn a_waiting_redaction_follows_its_event() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!follows:remote.example");
	let Early { target, redaction } = early(services, room, carol()).await?;
	let (target_id, redaction_id) = (target.0.clone(), redaction.0.clone());
	let row = || pending(services, room, [&target_id, &redaction_id]);

	receive(services, remote(), room, redaction).await?;
	receive(services, remote(), room, target).await?;

	let copy = stored(services, &target_id).await?;

	assert!(placed(services, &target_id).await?, "the message is placed");
	assert_eq!(redacted_by(services, &target_id).await?, redaction_id.as_str(), "redacted");
	assert_eq!(copy["content"], json!({}), "without its text");
	assert!(!row(), "taking the row");
	assert!(!placed(services, &redaction_id).await?, "ahead of the redaction");

	services.event_handler.release_queued().await;

	let positions = try_join(
		services.timeline.get_pdu_count(&target_id),
		services.timeline.get_pdu_count(&redaction_id),
	)
	.await?;

	let original = services
		.retention
		.get_original_pdu_json(&target_id)
		.await?;

	assert!(positions.0 < positions.1, "which then follows it");
	assert!(!soft_failed(services, &redaction_id).await?, "no longer soft-failed");
	assert_eq!(redacted_by(services, &target_id).await?, redaction_id.as_str(), "as before");
	assert_eq!(to_value(original)?["content"]["body"], "hello", "the original stands");

	Ok(())
}

/// A message its peer already redacted saves no original, neither as it arrives
/// nor as the redaction follows it.
///
/// What this server has of it is not the original.
#[tokio::test]
async fn a_message_that_came_redacted_saves_no_original() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!stripped:remote.example");
	let Early { target: (target_id, target), redaction } = early(services, room, carol()).await?;

	let target = (target_id.clone(), with_field(target, "content", json!({})));
	let redaction_id = redaction.0.clone();

	receive(services, remote(), room, redaction).await?;
	receive(services, remote(), room, target).await?;
	services.event_handler.release_queued().await;

	let original = services
		.retention
		.get_original_pdu_json(&target_id)
		.await;

	assert!(placed(services, &redaction_id).await?, "the redaction follows the message");
	assert!(original.is_missing(), "with no original saved");

	Ok(())
}

/// Erin's redaction, received first, leaves Bob's message whole and stays
/// soft-failed.
///
/// Only the message shows that its sender is on another server than Erin.
#[tokio::test]
async fn a_redaction_from_another_server_waits_and_is_refused() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!other:remote.example");
	let Early { target, redaction } = early(services, room, erin()).await?;
	let (target_id, redaction_id) = (target.0.clone(), redaction.0.clone());
	let row = || pending(services, room, [&target_id, &redaction_id]);

	receive(services, erin().server_name(), room, redaction).await?;

	assert!(row(), "her redaction waits, as nothing yet shows whose message it names");

	receive(services, remote(), room, target).await?;
	services.event_handler.release_queued().await;

	let copy = stored(services, &target_id).await?;

	assert_eq!(copy["content"]["body"], "hello", "the message arrives whole");
	assert!(redacted_by(services, &target_id).await?.is_null(), "naming no redaction");
	assert!(!row(), "taking the row");
	assert!(!placed(services, &redaction_id).await?, "her redaction stays out");
	assert!(soft_failed(services, &redaction_id).await?, "soft-failed");

	Ok(())
}

/// A message that comes through backfill releases the redaction waiting for it
/// as well.
///
/// Backfill places events in a write of its own rather than the append's.
#[tokio::test]
async fn backfill_releases_a_waiting_redaction() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!older:remote.example");
	let Early { target, redaction } = early(services, room, carol()).await?;
	let (target_id, redaction_id) = (target.0.clone(), redaction.0.clone());

	receive(services, remote(), room, redaction).await?;

	assert!(matches!(backfill(services, room, target).await?, Backfilled::Prepended));
	assert_eq!(redacted_by(services, &target_id).await?, redaction_id.as_str(), "redacted");

	services.event_handler.release_queued().await;

	assert!(placed(services, &redaction_id).await?, "the redaction follows");

	Ok(())
}

/// A redaction whose release was lost to a shutdown is appended when it is
/// offered again.
///
/// Its message is held by then, already redacted, so nothing is left to wait
/// for.
#[tokio::test]
async fn a_lost_release_is_made_good_when_offered_again() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!lost:remote.example");
	let Early { target, redaction } = early(services, room, carol()).await?;
	let (target_id, redaction_id) = (target.0.clone(), redaction.0.clone());

	receive(services, remote(), room, redaction.clone()).await?;
	receive(services, remote(), room, target).await?;

	assert_eq!(services.event_handler.lose_queued(), 1, "its release was queued");
	assert!(!placed(services, &redaction_id).await?, "and is lost");
	assert!(!pending(services, room, [&target_id, &redaction_id]), "with no row left");

	services
		.event_handler
		.clear_delivery_backoff(&redaction_id)
		.await;

	receive(services, remote(), room, redaction).await?;

	assert!(placed(services, &redaction_id).await?, "offered again, it is appended");
	assert!(!soft_failed(services, &redaction_id).await?, "no longer soft-failed");
	assert_eq!(redacted_by(services, &target_id).await?, redaction_id.as_str(), "as before");

	Ok(())
}

/// A redaction of a waiting redaction waits too.
///
/// The message's arrival releases the first redaction, whose own arrival releases
/// the second.
#[tokio::test]
async fn a_chain_of_waiting_redactions_is_released_in_order() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!chain:remote.example");
	let Early { target, redaction: first } = early(services, room, carol()).await?;
	let second = redaction_of(services, room, &first)?;
	let (target_id, first_id, second_id) = (target.0.clone(), first.0.clone(), second.0.clone());

	receive(services, remote(), room, second).await?;
	receive(services, remote(), room, first).await?;

	assert!(!placed(services, &first_id).await?, "the first waits for the message");
	assert!(!placed(services, &second_id).await?, "and the second for the first");

	receive(services, remote(), room, target).await?;
	services.event_handler.release_queued().await;

	let positions = try_join3(
		services.timeline.get_pdu_count(&target_id),
		services.timeline.get_pdu_count(&first_id),
		services.timeline.get_pdu_count(&second_id),
	)
	.await?;

	assert!(positions.0 < positions.1 && positions.1 < positions.2, "each after its event");
	assert_eq!(redacted_by(services, &target_id).await?, first_id.as_str(), "the message");
	assert_eq!(redacted_by(services, &first_id).await?, second_id.as_str(), "its redaction");

	Ok(())
}
