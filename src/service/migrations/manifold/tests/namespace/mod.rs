//! Tests that the state migration moves a store's markers into the namespace.
//!
//! A store of each lineage a server may bring starts through the migrations it
//! has pending, and the markers it holds keep their values.

use std::{
	pin::pin,
	sync::{Arc, atomic::Ordering},
	task::{Context, Wake, Waker},
};

use futures::StreamExt;
use tuwunel_core::{
	Error, Result, Server,
	result::NotFound,
	utils::{IterStream, ReadyExt},
};

use super::{
	COPIED, LINEAR, STALE, assert_reads_as_blobs, config, plant_stale, seed_room, seed_store,
};
use crate::{
	Services,
	migrations::{
		FOREIGN_LINEAGE_MARKER, REBUILD_LIVE_THREAD_ACTIVITY, SERVER_NAME_KEY,
		SPLIT_CONDUIT_HIGHLIGHT,
		manifold::{LEGACY_VERSION, MARKER},
		markers::{LOOSE, Marker, present as stamped, remove as remove_marker},
		migrations,
	},
	test_utils::{caught, phased_fixture},
};

/// Stops the server as soon as the write it watches for commits.
///
/// A map's watcher wakes it inside the call that commits, after the write, so
/// the ladder meets the stop at the next step it comes to.
struct Stop(Arc<Server>);

// A marker only the other server writes, so the translation leaves it alone.
const FOREIGN: &[u8] = b"unembed_unsigned_info";

#[tokio::test]
async fn a_tuwunel_store_migrates_into_the_namespace() -> Result {
	let Some((phase, fixture)) = phased_fixture(3, |_| config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;

	match phase {
		| 0 => {
			seed(services, LINEAR, LEGACY_VERSION).await?;

			// A store that ran every step a release had holds every frozen name.
			name_stamps(services, |stamp| stamp.is_none()).await;
		},
		| 1 => {
			assert_migrates(services).await?;
		},
		| _ => {
			let count = services.globals.current_count();

			assert_resumes(services).await?;
			assert_eq!(services.globals.current_count(), count, "it draws no position");
		},
	}

	db.engine.sync()
}

/// Starts a migrated store and asserts that the step does not run again.
///
/// The step clears the state maps before it builds, so a row it did not write
/// survives only where it is left out.
async fn assert_resumes(services: &Services) -> Result {
	plant_stale(services);

	let resumed = caught(migrations(services)).await;
	let stale = services.manifold.resolve(STALE).await?;

	assert_eq!(resumed, Ok(()), "the next start passes every gate and step");
	assert!(stale.is_some(), "and does not run the state migration again");

	Ok(())
}

#[tokio::test]
async fn a_conduit_store_migrates_into_the_namespace() -> Result {
	let Some((phase, fixture)) = phased_fixture(2, |_| config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let global = &services.db["global"];

	if phase == 0 {
		seed(services, LINEAR, 18).await?;
		global.remove(SERVER_NAME_KEY);

		return services.db.engine.sync();
	}

	assert_migrates(services).await?;

	let owner = global.get(SERVER_NAME_KEY).await.ok();

	assert_eq!(owner.as_deref(), Some(&b"localhost"[..]), "its users name the owner");
	assert_stamped_after(services, SPLIT_CONDUIT_HIGHLIGHT).await;

	Ok(())
}

/// Asserts that a step pending before the state migration ran after it and
/// stamped the namespace alone.
///
/// A step that runs leaves its stamp empty, so a value there would be the
/// seed's, moved with the others.
async fn assert_stamped_after(services: &Services, marker: &Marker) {
	let stamp = stamps(services, marker.name).await;

	assert_eq!(stamp, [None, Some(vec![1])], "{marker} is stamped in the namespace alone");
}

#[tokio::test]
async fn a_continuwuity_store_migrates_into_the_namespace() -> Result {
	let Some((phase, fixture)) = phased_fixture(2, |_| config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let global = &services.db["global"];

	if phase == 0 {
		seed(services, LINEAR, 22).await?;
		global.insert(FOREIGN_LINEAGE_MARKER, []);
		global.insert(FOREIGN, []);

		return services.db.engine.sync();
	}

	assert_migrates(services).await?;

	let lineage = global.get(FOREIGN_LINEAGE_MARKER).await;
	let loose = global.get(FOREIGN).await;
	let moved = services.db["stepid_marker"].get(FOREIGN).await;

	assert!(lineage.is_missing(), "the lineage key is deleted");
	assert!(loose.is_ok(), "a marker only the other server knows stays loose");
	assert!(moved.is_missing(), "and does not move");
	assert_stamped_after(services, SPLIT_CONDUIT_HIGHLIGHT).await;

	Ok(())
}

#[tokio::test]
async fn a_start_stopped_after_the_commit_resumes_namespaced() -> Result {
	let Some((phase, fixture)) = phased_fixture(3, |_| config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;
	let activity = REBUILD_LIVE_THREAD_ACTIVITY;

	match phase {
		| 0 => {
			seed(services, COPIED, LEGACY_VERSION).await?;
			remove_marker(db, activity)?;
		},
		| 1 => {
			let committed = pin!(db["stepid_marker"].watch_raw_prefix_once(MARKER.name));
			let stop = Waker::from(Arc::new(Stop(services.server.clone())));
			let armed = committed.poll(&mut Context::from_waker(&stop));

			assert!(armed.is_pending(), "the step has not committed");

			let stopped = migrations(services).await;
			let layout = db["global"].get(b"marker_layout").await.ok();

			assert!(
				stopped.as_ref().is_err_and(Error::is_interrupted),
				"the ladder stops after the commit: {stopped:?}"
			);

			assert!(stamped(db, MARKER).await?, "the step is stamped");
			assert_eq!(layout.as_deref(), Some(&[1][..]), "the namespace is selected");
			assert_eq!(stamps(services, activity.name).await, [None, None], "a later step waits");
		},
		| _ => {
			assert_resumes(services).await?;
			assert_reads_as_blobs(services).await?;
			assert_stamped_after(services, activity).await;
		},
	}

	db.engine.sync()
}

/// Seeds a store as the last release before the step left it, with one room, at
/// the version its server recorded.
///
/// No release gave its markers a value, the short-id repair's record aside.
/// Here each of the others carries its own name, so the test can tell a value
/// that moved from the empty stamp of a step that ran again.
async fn seed(services: &Services, room_id: &str, version: u64) -> Result {
	seed_store(services).await?;
	seed_room(services, room_id)?;
	services.globals.db.bump_database_version(version);

	name_stamps(services, |stamp| stamp.is_some_and(<[u8]>::is_empty)).await;

	Ok(())
}

/// Stamps each frozen marker `chosen` picks by its loose stamp, with the marker's
/// own name as the value.
///
/// No step reads these values, so a store that holds them migrates as one whose
/// stamps are empty.
async fn name_stamps<F>(services: &Services, chosen: F)
where
	F: Fn(Option<&[u8]>) -> bool + Sync,
{
	LOOSE
		.into_iter()
		.stream()
		.then(async |marker| (marker, stamps(services, marker.name).await))
		.ready_filter(|(_, [loose, _])| chosen(loose.as_deref()))
		.ready_for_each(|(marker, _)| services.db["global"].insert(marker.name, marker.name))
		.await;
}

/// Starts a seeded store and asserts that its state and its markers moved.
///
/// No frozen marker is loose. Each one the seed stamped is in the namespace, its
/// value behind its class.
async fn assert_migrates(services: &Services) -> Result {
	let seeded: Vec<_> = LOOSE
		.into_iter()
		.stream()
		.then(async |marker| (marker, stamps(services, marker.name).await))
		.collect()
		.await;

	let migrated = caught(migrations(services)).await;

	assert_eq!(migrated, Ok(()), "the store migrates");

	let [layout, _] = stamps(services, "marker_layout").await;
	let [_, stamp] = stamps(services, MARKER.name).await;

	assert_eq!(layout, Some(vec![1]), "the namespace is selected");
	assert_eq!(stamp, Some(vec![4]), "the step stamps its own marker");

	for (marker, [value, _]) in seeded {
		let [loose, stamp] = stamps(services, marker.name).await;
		let moved = value.map(|value| [&[1], &*value].concat());

		assert_eq!(loose, None, "{marker} is not loose");
		assert!(moved.is_none() || moved == stamp, "{marker} moves with its value: {stamp:?}");
	}

	assert_eq!(services.globals.db.database_version().await, u64::MAX, "the version");

	assert_reads_as_blobs(services).await
}

async fn stamps(services: &Services, name: &str) -> [Option<Vec<u8>>; 2] {
	let row = async |column: &str| {
		services.db[column]
			.get(name)
			.await
			.present()
			.expect("a marker's row reads")
			.map(|row| row.to_vec())
	};

	[row("global").await, row("stepid_marker").await]
}

impl Wake for Stop {
	fn wake(self: Arc<Self>) { self.wake_by_ref(); }

	fn wake_by_ref(self: &Arc<Self>) { self.0.stopping.store(true, Ordering::Release); }
}
