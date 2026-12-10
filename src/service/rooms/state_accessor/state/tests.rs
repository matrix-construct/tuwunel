//! Tests the state accessor's by-handle reads over seeded snapshots.

use std::sync::Arc;

use futures::StreamExt;
use ruma::{EventId, RoomId, event_id, events::StateEventType, room_id};
use tuwunel_core::{Error, Result, config::Figment, utils::IterStream};

use crate::{
	Services,
	rooms::{short::ShortStateHash, state_compressor::CompressedState},
	test_utils::{compress_state, fixture, save_room_state},
};

type Cell<'a> = (&'a StateEventType, &'a str, &'a EventId);

/// A handle no snapshot is saved under.
const UNSAVED: ShortStateHash = 1 << 40;

#[tokio::test]
async fn contains_reads_one_cell() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let accessor = &services.state_accessor;
	let (create, topic, name) =
		(StateEventType::RoomCreate, StateEventType::RoomTopic, StateEventType::RoomName);

	let shortstatehash = snapshot(services, &[(&create, "", event_id!("$create"))]).await?;

	services
		.short
		.get_or_create_shortstatekey(&topic, "")
		.await?;

	let never_interned = services.short.get_shortstatekey(&name, "").await;

	assert!(
		never_interned
			.as_ref()
			.is_err_and(Error::is_not_found),
		"the name's key was interned"
	);
	assert!(
		accessor
			.state_contains(shortstatehash, &create, "")
			.await,
		"the create's cell is absent"
	);

	assert!(
		!accessor
			.state_contains(shortstatehash, &topic, "")
			.await,
		"an interned key without a cell is present"
	);

	assert!(
		!accessor
			.state_contains(shortstatehash, &name, "")
			.await,
		"a key never interned is present"
	);

	assert!(
		!accessor
			.state_contains(UNSAVED, &create, "")
			.await,
		"an unsaved snapshot holds a cell"
	);

	Ok(())
}

async fn snapshot(services: &Services, cells: &[Cell<'_>]) -> Result<ShortStateHash> {
	let state: CompressedState = cells
		.iter()
		.copied()
		.stream()
		.then(|(event_type, state_key, event_id)| {
			compress_state(services, event_type, state_key, event_id)
		})
		.collect()
		.await;

	save_room_state(services, room(), Arc::new(state)).await
}

fn room() -> &'static RoomId { room_id!("!reads:localhost") }
