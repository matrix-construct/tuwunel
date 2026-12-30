//! A scan that fails in a step fails the start and leaves the step's marker
//! off, so the next start that can read runs the step again.
//!
//! The errors are real: a test overwrites the table files of one column, and
//! writes back what they held to repair it.

use tuwunel_core::{Result, config::Figment};

use super::config;
use crate::{
	Services,
	migrations::{
		CLEAR_SERVERNAME_STATUS, CLEAR_STATE_LOCAL_ERROR_MEMOS, REBUILD_LIVE_THREAD_ACTIVITY,
		REBUILD_RELATESTO_TYPED, fresh, marker_present,
		markers::{Marker, remove as remove_marker},
		migrate,
	},
	test_utils::{Damage, damage, fixture, pdu_id},
};

const LATEST: &str = "threadrootid_latestcount";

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
