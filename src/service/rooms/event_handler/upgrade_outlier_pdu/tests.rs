mod incoming;
mod soft_failed;

use std::{io::Error as IoError, iter::once, ops::Range, time::Duration};

use futures::{StreamExt, TryStreamExt};
use ruma::{
	EventId, OwnedEventId, RoomId, RoomVersionId, ServerName, UserId, events::StateEventType,
	room_id, server_name, signatures::Ed25519KeyPair, user_id,
};
use serde_json::{Value as JsonValue, json};
use tuwunel_core::{
	Error, Result,
	config::Figment,
	err,
	utils::{calculate_hash, continue_exponential_backoff, result::NotFound},
};
use tuwunel_database::{SEP, keyval::KeyBuf, serialize_key};

use super::{AuthCheckOutcome, UPGRADE_RETRY, current_state_auth_outcome};
use crate::{
	Services,
	test_utils::{
		compress_state, creator_join, failed_read, fixture, leaves, receive, remote_create,
		remote_key, remote_signed, timeline_room,
	},
};

/// An event signed by the remote, with its ID.
type SignedEvent = (OwnedEventId, JsonValue);

/// A remote room this server follows from its create event.
struct RemoteRoom {
	/// Signs the events a test adds to the room as the remote.
	key: Ed25519KeyPair,

	/// The room's create event, held in this server's timeline.
	create_id: OwnedEventId,

	/// The creator's join, signed by the remote and not yet received.
	join: SignedEvent,
}

#[tokio::test]
async fn current_state_auth_lookup_failure_propagates() {
	let auth_events: Result = Err(err!(Database("injected current-state lookup failure")));
	let outcome =
		current_state_auth_outcome(auth_events, async |()| Ok(AuthCheckOutcome::Allow)).await;

	assert!(matches!(outcome, Err(Error::Database(..))));
}

#[tokio::test]
async fn current_state_auth_evaluation_failure_propagates() {
	let outcome = current_state_auth_outcome(Ok(()), async |()| {
		Err(IoError::other("injected current-state auth failure").into())
	})
	.await;

	assert!(matches!(outcome, Err(Error::Io(..))));
}

#[test]
fn upgrade_retry_releases_after_the_window() {
	let Range { start, end } = UPGRADE_RETRY;

	assert!(continue_exponential_backoff(start, end, Duration::from_mins(4), 1));
	assert!(!continue_exponential_backoff(start, end, Duration::from_mins(6), 1));
}

#[test]
fn upgrade_retry_widens_but_stays_capped() {
	let Range { start, end } = UPGRADE_RETRY;

	assert!(continue_exponential_backoff(start, end, Duration::from_mins(6), 2));
	assert!(!continue_exponential_backoff(start, end, end, 1_000));
}

/// A federated event over a frontier row that cannot be decoded is refused with
/// the row's read error: it stays an outlier and nothing of its acceptance is
/// written.
///
/// The event's frontier replaces the scanned band, so the survivors of a scan
/// that skipped the row would drop that leaf unreferenced.
#[tokio::test]
async fn a_federated_event_over_an_unreadable_frontier_row_is_refused() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!damaged:remote.example");
	let RemoteRoom { create_id, join, .. } = remote_room(services, room).await?;
	let leaves = &services.db["roomid_pduleaves"];
	let prefix = [room.as_bytes(), &[SEP]].concat();
	let undecodable = [prefix.as_slice(), b"\xC3\x28"].concat();

	leaves.insert(&undecodable, b"");

	let scanned: Result<Vec<OwnedEventId>> = services
		.state
		.forward_extremities_checked(room)
		.map_ok(ToOwned::to_owned)
		.try_collect()
		.await;

	let unreadable = scanned.expect_err("the frontier scan must fail");
	let mapping_count = async || {
		services.db["statehash_shortstatehash"]
			.raw_keys()
			.count()
			.await
	};

	let mappings = mapping_count().await;
	let join_id = join.0.clone();
	let error = refused(services, room, join).await?;
	let rows: Vec<Vec<u8>> = leaves
		.raw_keys_prefix(&prefix)
		.map_ok(ToOwned::to_owned)
		.try_collect()
		.await?;

	let readable = [prefix.as_slice(), create_id.as_bytes()].concat();
	let memo = services.db["eventid_resolvedstate"]
		.get(&join_id)
		.await;

	let mappings_after = mapping_count().await;

	assert_eq!(error.to_string(), unreadable.to_string(), "the row's read error");
	assert!(memo.is_missing(), "with no resolved state memoized");
	assert_eq!(mappings_after, mappings, "nor a snapshot created");
	assert_eq!(rows, [readable, undecodable], "both leaves stay");

	Ok(())
}

/// A federated event whose probe of a leaf it does not cite fails is refused
/// with the read's error, with nothing of its write committed.
///
/// The room's frontier holds two sibling messages and the event cites one, so
/// its band must probe the other. The event stays an outlier.
#[tokio::test]
async fn a_federated_event_over_a_failed_reference_probe_is_refused() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!probe:remote.example");
	let RemoteRoom { key, create_id, join } = remote_room(services, room).await?;
	let join_id = join.0.clone();

	receive(services, remote(), room, join).await?;

	let message = |body: &str, depth: u64, parent: &OwnedEventId| {
		let message = json!({
			"type": "m.room.message",
			"content": { "msgtype": "m.text", "body": body },
			"room_id": room,
			"sender": bob(),
			"origin_server_ts": depth,
			"depth": depth,
			"prev_events": [parent],
			"auth_events": [create_id, join_id],
		});

		remote_signed(remote(), &key, &RoomVersionId::V11, message)
	};

	let first = message("first", 3, &join_id)?;
	let first_id = first.0.clone();

	receive(services, remote(), room, first).await?;
	receive(services, remote(), room, message("second", 3, &join_id)?).await?;

	let before = leaves(services, room).await;
	let shortstatehash = services
		.state
		.get_room_shortstatehash(room)
		.await?;

	let (event_id, event) = message("refused", 4, &first_id)?;

	services.pdu_metadata.reference_probe.fail();

	let error = receive(services, remote(), room, (event_id.clone(), event))
		.await
		.expect_err("the event must be refused");

	let after = leaves(services, room).await;
	let appended = services.timeline.get_pdu_id(&event_id).await;
	let outlier = services.timeline.get_outlier_pdu(&event_id).await;
	let state_after = services
		.state
		.get_room_shortstatehash(room)
		.await?;

	assert_eq!(error.to_string(), failed_read().to_string(), "the probe's read error");
	assert_eq!(before.len(), 2, "the frontier holds both siblings");
	assert_eq!(after, before, "both stay");
	assert!(appended.is_missing(), "the event is not accepted");
	assert!(outlier.is_ok(), "and stays an outlier");
	assert_eq!(state_after, shortstatehash, "the room's state is unchanged");

	Ok(())
}

/// A federated member event whose preceding snapshot's mapping cannot be read
/// is refused with that read's error before its memberships replay.
///
/// The read once followed the replay, so the member joined while the event
/// stayed off the timeline.
#[tokio::test]
async fn a_federated_event_over_an_unreadable_before_state_is_refused_unreplayed() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!before:remote.example");
	let RemoteRoom { create_id, join, .. } = remote_room(services, room).await?;
	let entry = compress_state(services, &StateEventType::RoomCreate, "", &create_id).await;
	let digest = calculate_hash(once(entry.as_slice()));
	let mappings = &services.db["statehash_shortstatehash"];

	mappings.insert(&digest, b"bad");

	let unreadable = services
		.short
		.get_shortstatehash(&digest)
		.await
		.expect_err("the mapping must be unreadable");

	let error = refused(services, room, join).await?;

	assert_eq!(error.to_string(), unreadable.to_string(), "the mapping's read error");

	Ok(())
}

/// A soft-failed federated event still records its preceding snapshot.
///
/// The creator's message follows its join but arrives after its leave, so it
/// passes against its own state and fails against the room's: it stays off the
/// timeline with its state recorded, which the upgrade now does ahead of the
/// replay.
#[tokio::test]
async fn a_soft_failed_federated_event_records_its_state() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!soft:remote.example");
	let RemoteRoom { key, create_id, join } = remote_room(services, room).await?;
	let join_id = join.0.clone();
	let creator = bob();

	receive(services, remote(), room, join).await?;

	let leave = json!({
		"type": "m.room.member",
		"state_key": creator,
		"content": { "membership": "leave" },
		"room_id": room,
		"sender": creator,
		"origin_server_ts": 2,
		"depth": 3,
		"prev_events": [join_id],
		"auth_events": [create_id, join_id],
	});

	let message = json!({
		"type": "m.room.message",
		"content": { "msgtype": "m.text", "body": "late" },
		"room_id": room,
		"sender": creator,
		"origin_server_ts": 3,
		"depth": 3,
		"prev_events": [join_id],
		"auth_events": [create_id, join_id],
	});

	let leave = remote_signed(remote(), &key, &RoomVersionId::V11, leave)?;
	let message = remote_signed(remote(), &key, &RoomVersionId::V11, message)?;
	let message_id = message.0.clone();

	receive(services, remote(), room, leave).await?;

	let handled = receive(services, remote(), room, message).await?;
	let soft_failed = services
		.pdu_metadata
		.is_event_soft_failed(&message_id)
		.await?;

	let appended = services.timeline.get_pdu_id(&message_id).await;
	let association = services
		.state
		.pdu_shortstatehash(&message_id)
		.await;

	assert!(handled.is_none(), "the message is not placed");
	assert!(soft_failed, "it is soft-failed");
	assert!(appended.is_missing(), "and stays off the timeline");
	assert!(association.is_ok(), "with its preceding state recorded");

	Ok(())
}

/// Creates a remote room whose create event this server holds in its timeline.
async fn remote_room(services: &Services, room: &RoomId) -> Result<RemoteRoom> {
	let (server, creator) = (remote(), bob());
	let key = remote_key(services, server)?;
	let create = remote_signed(server, &key, &RoomVersionId::V11, remote_create(room, creator))?;
	let create_id = create.0.clone();

	timeline_room(services, room, [create]).await?;

	let join = creator_join(room, creator.as_str(), &create_id);
	let join = remote_signed(server, &key, &RoomVersionId::V11, join)?;

	Ok(RemoteRoom { key, create_id, join })
}

/// Returns the key of `target`'s withheld sticky candidate in `room`.
///
/// The key's last byte is the row's kind, zero for a candidate; one marks a
/// redaction that arrived while the event was withheld.
async fn candidate_key(services: &Services, room: &RoomId, target: &EventId) -> Result<KeyBuf> {
	let shortroomid = services.short.get_shortroomid(room).await?;

	serialize_key((shortroomid, target, 0_u8))
}

/// Pushes `join` from the remote and returns the error that refused it.
///
/// The refusal must leave the event an outlier with no state recorded, and the
/// room's state and its creator's membership unchanged.
async fn refused(
	services: &Services,
	room: &RoomId,
	(join_id, join): SignedEvent,
) -> Result<Error> {
	let shortstatehash = services
		.state
		.get_room_shortstatehash(room)
		.await?;

	let error = receive(services, remote(), room, (join_id.clone(), join))
		.await
		.expect_err("the join must be refused");

	let appended = services.timeline.get_pdu_id(&join_id).await;
	let association = services.state.pdu_shortstatehash(&join_id).await;
	let state_after = services
		.state
		.get_room_shortstatehash(room)
		.await?;

	let joined = services.state_cache.is_joined(bob(), room).await;

	assert!(appended.is_missing(), "the join stays an outlier");
	assert!(association.is_missing(), "with no state recorded");
	assert_eq!(state_after, shortstatehash, "the room's state is unchanged");
	assert!(!joined, "and its creator is not joined");

	Ok(error)
}

fn remote() -> &'static ServerName { server_name!("remote.example") }

fn bob() -> &'static UserId { user_id!("@bob:remote.example") }
