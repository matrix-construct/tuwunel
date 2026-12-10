//! Tests the state accessor's by-handle reads over seeded snapshots.
//!
//! A snapshot holds short IDs alone, so a test that deletes a reverse mapping
//! after saving one tells an entry's presence apart from whether its IDs
//! resolve.

use std::sync::Arc;

use futures::{StreamExt, TryStreamExt};
use ruma::{EventId, OwnedEventId, RoomId, event_id, events::StateEventType, room_id};
use tuwunel_core::{Error, Result, at, config::Figment, utils::IterStream};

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

#[tokio::test]
async fn keyless_reads_cover_every_entry() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let accessor = &services.state_accessor;
	let member = StateEventType::RoomMember;
	let (create, unmapped, a, b) =
		(event_id!("$create"), event_id!("$unmapped"), event_id!("$a"), event_id!("$b"));

	let cells = [
		(&StateEventType::RoomCreate, "", create),
		(&StateEventType::RoomTopic, "", unmapped),
		(&member, "@a:localhost", a),
		(&member, "@b:localhost", b),
	];

	let shortstatehash = snapshot(services, &cells).await?;
	let shorteventid = services.short.get_shorteventid(unmapped).await?;
	let shortstatekey = services
		.short
		.get_shortstatekey(&member, "@b:localhost")
		.await?;

	services.db["shorteventid_eventid"].del(shorteventid);
	services.db["shortstatekey_statekey"].del(shortstatekey);

	let event_id: Result<OwnedEventId> = services
		.short
		.get_eventid_from_short(shorteventid)
		.await;

	let state_key = services
		.short
		.get_statekey_from_short(shortstatekey)
		.await;

	assert!(event_id.is_err(), "the topic's event ID still resolves");
	assert!(state_key.is_err(), "@b's state key still resolves");

	let entries: Vec<_> = accessor
		.state_full_shortids(shortstatehash)
		.map_ok(at!(1))
		.try_collect()
		.await?;

	let shorteventids: Vec<_> = accessor
		.state_full_shorteventids(shortstatehash)
		.try_collect()
		.await?;

	let event_ids: Vec<_> = accessor
		.state_full_event_ids(shortstatehash)
		.collect()
		.await;

	assert_eq!(entries.len(), 4, "the snapshot holds four entries");
	assert_eq!(shorteventids, entries, "the short event IDs are not every entry's, in order");
	assert_eq!(
		event_ids,
		[create, a, b].map(ToOwned::to_owned),
		"the event IDs are not the resolvable ones, in snapshot order"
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
