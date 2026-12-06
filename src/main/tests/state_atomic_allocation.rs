#![cfg(test)]

use std::{fs::remove_dir_all, path::PathBuf, sync::Arc};

use futures::StreamExt;
use tuwunel::{Args, Runtime, Server, async_run, async_start, async_stop};
use tuwunel_core::{
	Err, Result,
	ruma::{
		CanonicalJsonObject, event_id, events::TimelineEventType, room_id, serde::Raw, uint,
		user_id,
	},
};
use tuwunel_matrix::PduEvent;
use tuwunel_service::{
	Services,
	rooms::state_compressor::{CompressedState, Delta},
};

const SUCCESS_HASH: [u8; 32] = [0xA5; 32];
const FAILURE_HASH: [u8; 32] = [0x5A; 32];

struct DatabasePath(PathBuf);

impl Drop for DatabasePath {
	fn drop(&mut self) { remove_dir_all(&self.0).ok(); }
}

#[test]
fn state_hash_allocation_persists_an_atomic_pair() -> Result {
	let db_path = DatabasePath(Args::test_database_path("state-atomic-allocation"));

	// Prevent presence startup from consuming the global count under test.
	let args = Args::maintenance_test(&db_path.0)
		.with_option("presence.allow_local=false")
		.with_option("presence.allow_outgoing=false");

	let runtime = Runtime::new(Some(&args))?;
	let server = Server::new(Some(&args), Some(&runtime))?;
	let result = runtime.block_on(async {
		let services = async_start(&server).await?;
		let outcome = exercise(&services).await;
		let shutdown = server.server.shutdown();

		drop(services);

		let run = async_run(&server).await;
		let stop = async_stop(&server).await;

		outcome.and(shutdown).and(run).and(stop)
	});

	drop(runtime);

	result
}

async fn exercise(services: &Services) -> Result {
	let statediff = Arc::new(CompressedState::new());
	let delta = Delta {
		added: statediff.clone(),
		removed: statediff,
		diff_to_sibling: 1,
	};

	let (shortstatehash, already_existed) = services
		.short
		.get_or_create_shortstatehash(&SUCCESS_HASH, |txn, shortstatehash| {
			services
				.state_compressor
				.save_state_from_diff(txn, shortstatehash, delta, &[])
		})
		.await?;

	if already_existed {
		return Err!("new state hash reported as existing");
	}

	if services
		.short
		.get_shortstatehash(&SUCCESS_HASH)
		.await?
		!= shortstatehash
	{
		return Err!("state hash mapping did not resolve to its allocation");
	}

	let state = services
		.state_compressor
		.load_shortstatehash_info(shortstatehash)
		.await?;

	if state.len() != 1 || !state[0].full_state.is_empty() {
		return Err!("empty state diff did not load as one empty layer");
	}

	if !services.globals.pending_count().is_empty() {
		return Err!("successful allocation left a count permit pending");
	}

	let failure = services
		.short
		.get_or_create_shortstatehash(&FAILURE_HASH, |_, _| Err!("deliberate state diff failure"))
		.await;

	if failure.is_ok() {
		return Err!("failure callback did not abort allocation");
	}

	if services
		.short
		.get_shortstatehash(&FAILURE_HASH)
		.await
		.is_ok()
	{
		return Err!("failure callback published the state hash mapping");
	}

	if !services.globals.pending_count().is_empty() {
		return Err!("failure callback left a count permit pending");
	}

	let (existing, already_existed) = services
		.short
		.get_or_create_shortstatehash(&SUCCESS_HASH, |_, _| {
			Err!("existing state hash invoked the state diff callback")
		})
		.await?;

	if !already_existed || existing != shortstatehash {
		return Err!("existing state hash did not retain its allocation");
	}

	let prepared = services
		.state
		.prepare_local_state(&state_pdu()?)
		.await?;

	let (txn, staged) = services
		.state
		.stage_local_state(services.db.txn(), prepared);

	txn.execute();

	let snapshot_hash = staged.shortstatehash;

	drop(staged);

	let state = services
		.state_compressor
		.load_shortstatehash_info(snapshot_hash)
		.await?;

	let Some(state) = state.last() else {
		return Err!("appended state had no diff layer");
	};

	if state.shortstatehash != snapshot_hash || state.full_state.len() != 1 {
		return Err!("appended state event was not loaded");
	}

	forward_extremities_replace_exact_set(services).await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn forward_extremities_replace_exact_set(services: &Services) -> Result {
	let room = room_id!("!extremities:localhost");
	let other = room_id!("!extremities:localhost2");
	let a = event_id!("$a:localhost");
	let b = event_id!("$b:localhost");
	let c = event_id!("$c:localhost");
	let guard = services.state.mutex.lock(room).await;
	let other_guard = services.state.mutex.lock(other).await;

	services
		.state
		.set_forward_extremities(other, [a, c].into_iter(), &other_guard)
		.await?;

	for expected in [&[a, b][..], &[b, c][..], &[][..]] {
		services
			.state
			.set_forward_extremities(room, expected.iter().copied(), &guard)
			.await?;

		let actual = services
			.state
			.get_forward_extremities(room)
			.map(ToOwned::to_owned)
			.collect::<Vec<_>>()
			.await;

		assert_eq!(actual, expected);

		let unchanged = services
			.state
			.get_forward_extremities(other)
			.map(ToOwned::to_owned)
			.collect::<Vec<_>>()
			.await;

		assert_eq!(unchanged, [a, c]);
	}

	Ok(())
}

fn state_pdu() -> Result<PduEvent> {
	Ok(PduEvent {
		kind: TimelineEventType::RoomCreate,
		content: Raw::new(&CanonicalJsonObject::new())?,
		event_id: event_id!("$atomic-state-allocation:localhost").to_owned(),
		room_id: room_id!("!atomic-state-allocation:localhost").to_owned(),
		sender: user_id!("@atomic-state-allocation:localhost").to_owned(),
		state_key: Some("".into()),
		redacts: None,
		prev_events: Default::default(),
		auth_events: Default::default(),
		origin_server_ts: uint!(0),
		depth: uint!(1),
		hashes: Default::default(),
		origin: None,
		unsigned: None,
		sticky: None,
	})
}
