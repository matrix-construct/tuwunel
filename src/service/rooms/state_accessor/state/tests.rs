//! Tests the state accessor's by-handle reads over seeded snapshots.
//!
//! A snapshot holds short IDs alone, so a test that deletes a reverse mapping
//! after saving one tells an entry's presence apart from whether its IDs
//! resolve.

use std::sync::Arc;

use futures::{Stream, StreamExt, TryStreamExt, future::join3};
use ruma::{
	EventId, OwnedEventId, RoomId, UserId, event_id, events::StateEventType, room_id, user_id,
};
use tuwunel_core::{Error, Result, at, config::Figment, itertools::Itertools, utils::IterStream};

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

	unmap_event(services, unmapped).await?;
	unmap_key(services, &member, "@b:localhost").await?;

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

#[tokio::test]
async fn each_omitted_member_removes_one_occurrence() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let accessor = &services.state_accessor;
	let (member, pinned) = (StateEventType::RoomMember, StateEventType::RoomPinnedEvents);
	let (joiner, hero) = (user_id!("@joiner:localhost"), user_id!("@hero:localhost"));
	let (create, joined) = (event_id!("$create"), event_id!("$joiner"));
	let (heroic, gone) = (event_id!("$hero"), event_id!("$gone"));
	let (bad, twin) = (event_id!("$bad"), event_id!("$twin"));

	// Keys intern in this order, so the unresolvable `@gone` precedes `@other`.
	let cells = [
		(&StateEventType::RoomCreate, "", create),
		(&member, joiner.as_str(), joined),
		(&member, hero.as_str(), heroic),
		(&member, "@gone:localhost", gone),
		(&member, "@other:localhost", event_id!("$other")),
		(&member, "not-a-user", bad),
		(&StateEventType::RoomTopic, "", event_id!("$unmapped")),
		(&member, "@twin:localhost", twin),
		(&member, "@twin2:localhost", twin),
		(&pinned, "", twin),
	];

	let shortstatehash = snapshot(services, &cells).await?;

	unmap_key(services, &member, "@gone:localhost").await?;
	unmap_key(services, &pinned, "").await?;
	unmap_event(services, event_id!("$unmapped")).await?;

	let omit = |user_id: &UserId| user_id != joiner && user_id != hero;
	let retained = accessor.state_full_event_ids_omitting_members(shortstatehash, omit);
	let retained_all = accessor.state_full_event_ids_omitting_members(shortstatehash, |_| false);
	let every = accessor.state_full_event_ids(shortstatehash);

	let (retained, retained_all, every) =
		join3(sorted(retained), sorted(retained_all), sorted(every)).await;

	assert_eq!(
		retained,
		[bad, create, gone, heroic, joined, twin].map(ToOwned::to_owned),
		"the read is not every resolvable event less one occurrence per omitted member"
	);

	assert_eq!(retained_all, every, "omitting no member is not the key-less read");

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

/// Deletes a key's reverse mapping, keeping the forward one, so a read still
/// finds the key's short ID but cannot resolve it.
async fn unmap_key(services: &Services, event_type: &StateEventType, state_key: &str) -> Result {
	let shortstatekey = services
		.short
		.get_shortstatekey(event_type, state_key)
		.await?;

	services.db["shortstatekey_statekey"].del(shortstatekey);

	let resolved = services
		.short
		.get_statekey_from_short(shortstatekey)
		.await;

	assert!(resolved.is_err(), "the key ({event_type}, {state_key:?}) still resolves");
	Ok(())
}

/// Deletes an event's reverse mapping, keeping the forward one, so a snapshot
/// still holds the event's short ID but cannot resolve it.
async fn unmap_event(services: &Services, event_id: &EventId) -> Result {
	let shorteventid = services.short.get_shorteventid(event_id).await?;

	services.db["shorteventid_eventid"].del(shorteventid);

	let resolved: Result<OwnedEventId> = services
		.short
		.get_eventid_from_short(shorteventid)
		.await;

	assert!(resolved.is_err(), "{event_id} still resolves");
	Ok(())
}

async fn sorted<EventIds>(event_ids: EventIds) -> Vec<OwnedEventId>
where
	EventIds: Stream<Item = OwnedEventId>,
{
	event_ids
		.collect::<Vec<_>>()
		.await
		.into_iter()
		.sorted_unstable()
		.collect()
}

fn room() -> &'static RoomId { room_id!("!reads:localhost") }
