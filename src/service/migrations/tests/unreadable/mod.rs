//! A scan that fails in a step fails the start and leaves the step's marker
//! off, so the next start that can read runs the step again.
//!
//! One corrupt event row is passed over instead, since it would refuse every
//! start.
//!
//! The errors are real: a test overwrites the table files of one column, and
//! writes back what they held to repair it.

use std::sync::Arc;

use ruma::{room_id, user_id};
use serde_json::json;
use tuwunel_core::{Result, config::Figment};
use tuwunel_database::{Json, Map};
use tuwunel_matrix::PduCount;

use super::{config, set_root_count};
use crate::{
	Services,
	migrations::{
		CLEAR_SERVERNAME_STATUS, CLEAR_STATE_LOCAL_ERROR_MEMOS, FIX_ROOMUSERID_JOINED,
		REBUILD_LIVE_THREAD_ACTIVITY, REBUILD_RELATESTO_TYPED, fresh, marker_present,
		markers::{Marker, remove as remove_marker},
		migrate,
	},
	test_utils::{Damage, damage, fixture, pdu_id, public_room, timeline_room},
};

const EVENTS: &str = "pduid_pdu";
const LATEST: &str = "threadrootid_latestcount";
const RELATIONS: &str = "tofrom_relation";

/// A column a step cannot clear withholds the step's marker, and is cleared by
/// the next start that can read it.
///
/// A marker stamped over a partial clear would leave the old rows for good.
#[tokio::test]
async fn a_failed_clear_withholds_its_marker() -> Result {
	let Some(fixture) = fixture(uncached()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	fresh(services).await?;

	for (marker, column) in [
		(REBUILD_RELATESTO_TYPED, "relatesto_typed"),
		(CLEAR_SERVERNAME_STATUS, "servername_status"),
		(CLEAR_STATE_LOCAL_ERROR_MEMOS, "eventid_resolvedstate"),
		(REBUILD_LIVE_THREAD_ACTIVITY, "threadactivityid_rootid"),
		(REBUILD_LIVE_THREAD_ACTIVITY, LATEST),
	] {
		let map = &services.db[column];

		map.insert(&pdu_id(1), pdu_id(1));
		assert_withheld(services, marker, column).await?;

		assert_eq!(map.count().await, 0, "{column} is cleared once it reads");
	}

	Ok(())
}

fn uncached() -> Figment {
	config()
		.merge(("cache.pdu_capacity", 0))
		.merge(("cache.eventid_pdu_capacity", 0))
		.merge(("cache.servername_status_capacity", 0))
		.merge(("rocksdb.cache_capacity_mb", 0.0))
}

/// Runs a step before and after repairing an unreadable column.
///
/// The first start fails with the step's marker still off, and the second
/// stamps it.
#[tracing::instrument(level = "debug", skip_all)]
async fn assert_withheld(services: &Services, marker: &Marker, column: &str) -> Result {
	let damage = refused(services, marker, column).await?;

	finished(services, marker, damage).await
}

/// Damages a column and starts with the step's marker off, which must fail
/// and leave it off.
///
/// The column is still damaged on return, so a caller can check what the failed
/// start wrote.
#[tracing::instrument(level = "debug", skip_all)]
async fn refused(services: &Services, marker: &Marker, column: &str) -> Result<Damage> {
	let damage = damage(services, column).await?;

	remove_marker(&services.db, marker)?;

	assert!(migrate(services).await.is_err(), "{column}: the start fails");
	assert!(!marker_present(services, marker).await?, "{column}: the marker is withheld");

	Ok(damage)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn finished(services: &Services, marker: &Marker, damage: Damage) -> Result {
	damage.repair()?;
	migrate(services).await?;

	assert!(marker_present(services, marker).await?, "the next start stamps the marker");

	Ok(())
}

/// One cache that cannot be cleared keeps no other from clearing.
///
/// The admin command attempts every cache and logs the failures.
#[tokio::test]
async fn a_failed_cache_clear_leaves_the_others() -> Result {
	let Some(fixture) = fixture(uncached()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let [failing, others @ ..] = [
		"roomid_spacehierarchy",
		"authchainkey_authchain",
		"eventid_backoff",
		"eventid_resolvedstate",
		"roomid_version",
	];

	others
		.into_iter()
		.chain([failing])
		.for_each(|column| services.db[column].insert(b"key", b"value"));

	let damage = damage(services, failing).await?;

	services.clear_cache().await;

	for column in others {
		assert_eq!(services.db[column].count().await, 0, "{column} is cleared");
	}

	damage.repair()?;

	assert_eq!(services.db[failing].count().await, 1, "{failing} kept its row");

	Ok(())
}

/// A relation walk that fails lists no thread from what it read so far.
///
/// The root's summary counts a reply, so a walk cut short would list the thread
/// at its root.
#[tokio::test]
async fn a_failed_relation_walk_lists_no_thread() -> Result {
	let Some(fixture) = fixture(uncached()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let latest = seed_thread(services).await?;

	let damage = refused(services, REBUILD_LIVE_THREAD_ACTIVITY, RELATIONS).await?;

	assert!(latest.get(&pdu_id(1)).await.is_err(), "the thread is not listed");

	finished(services, REBUILD_LIVE_THREAD_ACTIVITY, damage).await?;

	let latest = latest.get(&pdu_id(1)).await?;

	assert_eq!(*latest, PduCount::Normal(2).to_be_bytes(), "the thread's latest is its reply");

	Ok(())
}

/// Seeds a new database with a thread whose root counts its one reply,
/// and returns the index of each thread's latest position.
///
/// The root is at 1 and the reply at 2, related through the index.
#[tracing::instrument(level = "debug", skip_all)]
async fn seed_thread(services: &Services) -> Result<&Arc<Map>> {
	let reply = json!({
		"type": "m.room.message", "event_id": "$reply:localhost", "room_id": "!thread:localhost",
		"sender": "@alice:localhost", "origin_server_ts": 1, "depth": 1, "hashes": { "sha256": "hash" },
		"prev_events": [], "auth_events": [],
		"content": { "m.relates_to": { "rel_type": "m.thread", "event_id": "$root:localhost" } },
	});

	fresh(services).await?;
	set_root_count(services, 1);
	services.db[EVENTS].raw_put(pdu_id(2), Json(&reply));
	services.db["threadid_userids"].insert(&pdu_id(1), "@alice:localhost");

	let relation = [1, 2]
		.map(|count| PduCount::Normal(count).to_be_bytes())
		.concat();

	services.db[RELATIONS].insert(&relation, []);

	Ok(&services.db[LATEST])
}

/// A thread's corrupt events are passed over, and the start goes on.
///
/// A root that cannot be read is not listed. One written since the damage reads,
/// and is listed at itself, for the reply it counts is still corrupt.
#[tokio::test]
async fn a_corrupt_thread_event_refuses_no_start() -> Result {
	let Some(fixture) = fixture(uncached()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let latest = seed_thread(services).await?;

	let damage = damage(services, EVENTS).await?;

	started(services, REBUILD_LIVE_THREAD_ACTIVITY).await?;

	assert!(latest.get(&pdu_id(1)).await.is_err(), "a corrupt root is not listed");

	set_root_count(services, 1);
	started(services, REBUILD_LIVE_THREAD_ACTIVITY).await?;
	damage.repair()?;

	let latest = latest.get(&pdu_id(1)).await?;

	assert_eq!(*latest, PduCount::Normal(1).to_be_bytes(), "a corrupt reply is no reply");

	Ok(())
}

/// Starts with a step's marker off, which must succeed and stamp it.
///
/// The marker comes off each time, for a stamped step would not run at all.
#[tracing::instrument(level = "debug", skip_all)]
async fn started(services: &Services, marker: &Marker) -> Result {
	remove_marker(&services.db, marker)?;

	let start = migrate(services).await;

	assert!(start.is_ok(), "the start goes on: {start:?}");
	assert!(marker_present(services, marker).await?, "and stamps the marker");

	Ok(())
}

/// The membership repair scans the rooms, a room's members and its servers, and
/// fails on each, but passes over a member whose event is corrupt.
///
/// One marker covers the three scans, so any of them cut short would record a
/// partial repair as done.
#[tokio::test]
async fn the_membership_repair_fails_on_each_scan() -> Result {
	let Some(fixture) = fixture(uncached()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let state_cache = &services.state_cache;
	let room = room_id!("!members:localhost");
	let bob = user_id!("@bob:localhost");

	fresh(services).await?;
	timeline_room(services, room, public_room(services, room)?).await?;

	for column in ["roomid_shortroomid", "roomuserid_joined", "roomserverids"] {
		assert_withheld(services, FIX_ROOMUSERID_JOINED, column).await?;
	}

	let damage = damage(services, EVENTS).await?;

	started(services, FIX_ROOMUSERID_JOINED).await?;
	damage.repair()?;

	let joined = state_cache.room_joined_count(room).await?;

	assert!(state_cache.is_joined(bob, room).await, "the member stays joined");
	assert_eq!(joined, 1, "and counted");

	Ok(())
}
