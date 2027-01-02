use std::ops::Deref;

use futures::{StreamExt, TryFutureExt, TryStreamExt};
use ruma::{EventId, OwnedEventId, RoomId, event_id, events::StateEventType, room_id, user_id};
use serde_json::{from_value, json};
use tuwunel_core::{
	Result, at,
	itertools::Itertools,
	ref_at,
	utils::{IterStream, result::NotFound, stream::Tools},
};
use tuwunel_database::serialize_key;
use tuwunel_matrix::{
	Event, EventTypeExt, PduEvent, TypeStateKey, room::state::resolution::StateMap,
};

use super::StateView;
use crate::{
	Services,
	rooms::{
		manifold::key::{MainKey, Position},
		short::ShortStateHash,
		state_accessor::Service,
	},
	test_utils::{
		alice, fixture, manifold_cells, manifold_fixture, manifold_state, missed, missed_once,
		owned_id, pdu_json, refused, save_room_state, store_state_event, store_unplaced_state,
		with_state_key, without_admin_room,
	},
};

// What each full read of one view gives, in no order.
#[derive(Debug, PartialEq)]
struct Reads {
	pdus: Vec<OwnedEventId>,
	full: Vec<(TypeStateKey, OwnedEventId)>,
	strict: Vec<OwnedEventId>,
	keyed_ids: Vec<(TypeStateKey, OwnedEventId)>,
}

#[tokio::test]
async fn point_reads_route_by_meta_row() -> Result {
	let Some((fixture, seeded)) = manifold_fixture().await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let accessor = &services.state_accessor;
	let bob = user_id!("@bob:localhost");
	let (member, topic) = (StateEventType::RoomMember, StateEventType::RoomTopic);
	let topic_a = event_id!("$topic_a");
	let read = async |view: &StateView,
	                  event_type: &StateEventType,
	                  state_key: &str|
	       -> Result<Option<OwnedEventId>> {
		accessor
			.view_get(view, event_type, state_key)
			.map_ok(|pdu| owned_id(&pdu))
			.await
			.optional()
	};

	for (index, handle) in seeded.versions.into_iter().enumerate() {
		for (event_type, state_key, held) in manifold_cells() {
			let answer = read(&handle.into(), &event_type, state_key).await?;

			assert_eq!(answer.as_deref(), held[index], "{event_type} {state_key:?} at {handle}");
		}
	}

	let short = &services.short;
	let departed = short.get_shorteventid(&seeded.departure).await?;
	let sent = short.get_shorteventid(&seeded.message).await?;
	let departure = services
		.timeline
		.get_pdu(&seeded.departure)
		.await?;

	let message = services.timeline.get_pdu(&seeded.message).await?;
	let read_checked = async |view: &StateView| -> Result<_> {
		accessor
			.check_view_room(view, &seeded.room_id)
			.await?;

		let membership = read(view, &member, bob.as_str()).await?;
		let topic = read(view, &topic, "").await?;

		Ok((membership, topic))
	};

	let base = seeded.record_first(services, [departed, sent]);
	let (built, view) = accessor
		.resolutions(accessor.state_after_event(&departure))
		.await;

	let view = view?;
	let (resolved, answers) = accessor.resolutions(read_checked(&view)).await;
	let expected = (Some(seeded.departure.clone()), Some(topic_a.to_owned()));
	let plain = accessor.state_after_event(&message).await?;
	let (plain_resolved, plain_topic) = accessor
		.resolutions(read(&plain, &topic, ""))
		.await;

	assert_eq!(answers?, expected, "the view over {base} reads its cell, then its base");
	assert_eq!(built, 1, "building the view over {base} resolves it once");
	assert_eq!(resolved, 0, "the view over {base} carries its version to its reads");
	assert_eq!(plain, StateView::from(base), "a carried version makes no other view of {base}");
	assert_eq!(plain_topic?.as_deref(), Some(topic_a), "the topic at {base}");
	assert_eq!(plain_resolved, 0, "a message's view over {base} carries its version too");

	let unresolved = StateView::from(base);
	let (resolved, answer) = accessor
		.resolutions(read(&unresolved, &topic, ""))
		.await;

	assert_eq!(answer?.as_deref(), Some(topic_a), "the first state's topic");
	assert_eq!(resolved, 1, "a view built from a bare handle resolves it at the read");

	Ok(())
}

#[tokio::test]
async fn full_reads_route_by_meta_row() -> Result {
	let Some((fixture, seeded)) = manifold_fixture().await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let accessor = &services.state_accessor;

	for (index, handle) in seeded.versions.into_iter().enumerate() {
		let answer = reads(accessor, &handle.into()).await?;

		assert_eq!(answer, expected_reads(manifold_state(index)), "the state at {handle}");
	}

	let dave = store_dave(services, &seeded.room_id)?;
	let first = seeded.versions[0];
	let cells = [
		("@bob:localhost", &*seeded.departure, 7),
		("@dave:localhost", dave.event_id(), 8),
	];

	for (state_key, event_id, count) in cells {
		let cell = (StateEventType::RoomMember.with_state_key(state_key), event_id.to_owned());
		let others = manifold_state(0).filter(|(key, _)| *key != cell.0);
		let expected = expected_reads(others.chain([cell.clone()]));
		let answer = overlaid_reads(services, event_id, first).await?;

		assert_eq!(expected.pdus.len(), count, "the cells {event_id} is set among");
		assert_eq!(answer, expected, "the first state with the cell of {event_id} set to it");
	}

	let unresolved = StateView::from(first);

	assert_eq!(
		resolved_by_reads(accessor, &unresolved).await,
		[1; 4],
		"each read of a view built from a bare handle resolves it once"
	);

	Ok(())
}

/// A view over the room's current state replaces its cell there, and no other.
///
/// The state keys extend one another, and the current state orders them otherwise
/// than an older state does.
#[tokio::test]
#[tracing::instrument(level = "debug", skip_all)]
async fn a_view_over_current_state_applies_its_cell_once() -> Result {
	let Some(fixture) = fixture(without_admin_room()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room_id = room_id!("!current:localhost");
	let custom = StateEventType::from("org.example.cell");
	let store = async |event_id, cell| {
		store_state_event(services, room_id, event_id, alice(), cell, &json!({})).await
	};

	let state = StateMap::from([
		store(event_id!("$create"), (&StateEventType::RoomCreate, "")).await?,
		store(event_id!("$empty"), (&custom, "")).await?,
		store(event_id!("$a"), (&custom, "a")).await?,
		store(event_id!("$aa"), (&custom, "aa")).await?,
	]);

	let replaced = store(event_id!("$other"), (&custom, "a")).await?;
	let pointer = save_room_state(services, room_id, &state).await?;
	let expected = state
		.into_iter()
		.filter(|(key, _)| key.ne(&replaced.0))
		.chain([replaced.clone()]);

	assert_eq!(
		overlaid_reads(services, &replaced.1, pointer).await?,
		expected_reads(expected),
		"the current state with one cell replaced"
	);

	Ok(())
}

/// What [`reads`] gives for a view that selects `cells`.
///
/// The event IDs are sorted apart from the keyed cells, as each read's answer is.
fn expected_reads<Cells>(cells: Cells) -> Reads
where
	Cells: Iterator<Item = (TypeStateKey, OwnedEventId)>,
{
	let cells = cells.sorted_unstable().collect_vec();
	let event_ids = cells
		.iter()
		.map(ref_at!(1))
		.cloned()
		.sorted_unstable()
		.collect_vec();

	Reads {
		pdus: event_ids.clone(),
		full: cells.clone(),
		strict: event_ids,
		keyed_ids: cells,
	}
}

/// Stores Dave's join as an event outside the manifold room's states.
///
/// None of the states holds his cell, so a view of it adds one.
fn store_dave(services: &Services, room_id: &RoomId) -> Result<PduEvent> {
	let (dave, event_id) = (user_id!("@dave:localhost"), event_id!("$dave"));
	let join = json!({ "membership": "join" });
	let join = pdu_json(event_id, room_id, dave, "m.room.member", &join);
	let join = with_state_key(join, dave.as_str());

	services
		.timeline
		.add_pdu_outlier(event_id, &from_value(join.clone())?);

	Ok(from_value(join)?)
}

/// Each strict read of a view over a state with no version returns one error.
///
/// The legacy snapshot under the handle is complete, so a fallback would return
/// both of its events. The view of an event recorded with that state is not built
/// at all, so its caller can choose another state.
#[tokio::test]
async fn a_view_over_a_state_with_no_version_misses() -> Result {
	let Some(fixture) = fixture(without_admin_room()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let accessor = &services.state_accessor;
	let handle = store_unplaced_state(services, room_id!("!unplaced:localhost")).await?;
	let view = StateView::from(handle);
	let create = accessor
		.view_get(&view, &StateEventType::RoomCreate, "")
		.await;

	let keyed: Vec<_> = accessor.view_keyed(&view).collect().await;
	let strict = strict_ids(accessor, view).await;

	let join = services
		.timeline
		.get_pdu(event_id!("$unplaced_join"))
		.await?;

	let shorteventid = services
		.short
		.get_shorteventid(join.event_id())
		.await?;

	services
		.state
		.put_event_state((shorteventid, handle));

	let after = accessor.state_after_event(&join).await;

	assert!(missed(&create), "the create event: {create:?}");
	assert!(missed_once(&keyed), "the keyed entries are not one error: {keyed:?}");
	assert!(missed_once(&strict), "the PDUs are not one error: {strict:?}");
	assert!(missed(&after), "the state after the join: {after:?}");

	Ok(())
}

async fn strict_ids(accessor: &Service, view: StateView) -> Vec<Result<OwnedEventId>> {
	accessor
		.view_full_pdus_strict(view)
		.map_ok(|pdu| owned_id(&pdu))
		.collect()
		.await
}

#[tokio::test]
async fn a_strict_view_read_fails_whole_on_a_damaged_last_cell() -> Result {
	let Some((fixture, seeded)) = manifold_fixture().await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let accessor = &services.state_accessor;
	let handle = seeded.versions[0];
	let last: MainKey<'_> = (&seeded.room_id, "org.example.cell", "a", Position(handle));

	services.db["roomcellposition_shorteventid"].insert(&serialize_key(last)?, [1_u8, 2, 3]);

	let read = strict_ids(accessor, handle.into()).await;

	assert!(
		matches!(read.as_slice(), [Err(_)]),
		"a version with a damaged last cell is not one error: {read:?}"
	);

	Ok(())
}

#[tokio::test]
async fn a_routed_view_reads_on_its_route() -> Result {
	let Some((fixture, seeded)) = manifold_fixture().await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let accessor = &services.state_accessor;
	let (create, member) = (StateEventType::RoomCreate, StateEventType::RoomMember);
	let bare = StateView::from(seeded.versions[0]);
	let (resolved, view) = accessor
		.resolutions(accessor.route_view(bare.clone()))
		.await;

	assert_eq!(resolved, 1, "routing a view resolves its base once");
	assert_eq!(view, bare, "routing a view changes nothing it selects");

	let cells = [
		(&create, "", event_id!("$create")),
		(&StateEventType::RoomTopic, "", event_id!("$topic_a")),
		(&member, "@alice:localhost", event_id!("$alice")),
	];

	for (event_type, state_key, event_id) in cells {
		let (resolved, pdu) = accessor
			.resolutions(accessor.view_get(&view, event_type, state_key))
			.await;

		assert_eq!(pdu?.event_id(), event_id, "{event_type} {state_key:?} of the routed view");
		assert_eq!(resolved, 0, "{event_type} {state_key:?} resolved the routed view again");
	}

	let (resolved, again) = accessor
		.resolutions(accessor.route_view(view.clone()))
		.await;

	assert_eq!((resolved, again), (0, view), "a view that carries a version keeps it");

	let departure = services
		.timeline
		.get_pdu(&seeded.departure)
		.await?;

	let departed = StateView::state_after_event_unresolved(seeded.versions[0], &departure);
	let departed = accessor.route_view(departed).await;
	let bob = accessor
		.view_get(&departed, &member, "@bob:localhost")
		.await?;

	assert_eq!(bob.event_id(), seeded.departure, "routing a view keeps its cell");

	services.manifold.meta_read.fail();

	let unrouted = accessor.route_view(bare.clone()).await;
	let read = accessor.view_get(&unrouted, &create, "").await;

	assert_eq!(unrouted, bare, "a failed resolution keeps the view");
	assert!(refused(&read), "a view whose base does not resolve answered {read:?}");

	Ok(())
}

/// A view sets its cell in the entries of its base, by the cell's own key.
///
/// Bob's leave takes the place of his join, and Dave's join, whose key the base
/// lacks, is one more entry.
#[tokio::test]
async fn a_views_cell_sets_its_key() -> Result {
	let Some((fixture, seeded)) = manifold_fixture().await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let accessor = &services.state_accessor;
	let base = seeded.versions[0];
	let member = &StateEventType::RoomMember;
	let bob = (member.with_state_key("@bob:localhost"), event_id!("$bob").to_owned());
	let departed = (bob.0.clone(), seeded.departure.clone());
	let departure = services
		.timeline
		.get_pdu(&seeded.departure)
		.await?;

	let held = accessor.state_full_keyed_complete(base).await?;
	let state: StateMap<_> = held.iter().cloned().collect();
	let others = |state: &StateMap<OwnedEventId>| {
		state
			.iter()
			.filter(|&(key, _)| key.ne(&bob.0))
			.map(|(key, event_id)| (key.clone(), event_id.clone()))
			.collect_vec()
	};

	let view = StateView::state_after_event_unresolved(base, &departure);
	let after = view.clone().apply_to_state(state.clone());
	let listed = view.apply_to_state(held.clone());

	assert_eq!(after.get(&bob.0), Some(&seeded.departure), "the map's holder is not replaced");
	assert_eq!(others(&after), others(&state), "the map's other cells changed");
	assert_eq!(listed.last(), Some(&departed), "the list's last entry is not the cell");
	assert!(listed.starts_with(&held), "the list lost an entry of its base: {listed:?}");

	let dave = store_dave(services, &seeded.room_id)?;
	let dave_join = dave.event_id();
	let shorteventid = services
		.short
		.get_or_create_shorteventid(dave_join)
		.await?;

	services
		.state
		.put_event_state((shorteventid, base));

	let after = accessor
		.state_after_event(&dave)
		.await?
		.apply_to_state(state.clone());

	let dave_key = member.with_state_key("@dave:localhost");

	assert_eq!(
		after.get(&dave_key).map(Deref::deref),
		Some(dave_join),
		"a cell whose key the base lacks is not added"
	);

	assert_eq!(after.len(), state.len().saturating_add(1), "another cell changed");

	let plain = StateView::from(base).apply_to_state(state.clone());

	assert_eq!(plain, state, "a view without a cell changed its base");

	Ok(())
}

async fn reads(accessor: &Service, view: &StateView) -> Result<Reads> {
	let strict: Vec<_> = accessor
		.view_full_pdus_strict(view.clone())
		.map_ok(|pdu| owned_id(&pdu))
		.try_collect()
		.await?;

	let strict: Vec<_> = strict.stream().collect_sorted().await;
	let keyed_ids: Vec<_> = accessor
		.view_full_keyed_ids(view.clone())
		.collect_sorted()
		.await;

	let pdus: Vec<_> = accessor
		.view_full_pdus(view.clone())
		.map(|pdu| owned_id(&pdu))
		.collect_sorted()
		.await;

	let full: Vec<_> = accessor
		.view_full(view.clone())
		.map(|(key, pdu)| (key, owned_id(&pdu)))
		.collect_sorted()
		.await;

	Ok(Reads { pdus, full, strict, keyed_ids })
}

/// Reads the view of an event whose own state is `base`.
///
/// The view carries its base's version, so none of its reads may resolve it
/// again.
async fn overlaid_reads(
	services: &Services,
	event_id: &EventId,
	base: ShortStateHash,
) -> Result<Reads> {
	let accessor = &services.state_accessor;
	let event = services.timeline.get_pdu(event_id).await?;
	let shorteventid = services
		.short
		.get_or_create_shorteventid(event_id)
		.await?;

	services
		.state
		.put_event_state((shorteventid, base));

	let view = accessor.state_after_event(&event).await?;
	let resolved = resolved_by_reads(accessor, &view).await;

	assert_eq!(
		resolved, [0; 4],
		"a read of the view of {event_id} over {base} resolved it again"
	);

	reads(accessor, &view).await
}

// The counts are of the PDUs, the keyed PDUs, the strict PDUs and the keyed IDs.
async fn resolved_by_reads(accessor: &Service, view: &StateView) -> [usize; 4] {
	let view = || view.clone();
	let counts = [
		accessor
			.resolutions(accessor.view_full_pdus(view()).count())
			.await,
		accessor
			.resolutions(accessor.view_full(view()).count())
			.await,
		accessor
			.resolutions(accessor.view_full_pdus_strict(view()).count())
			.await,
		accessor
			.resolutions(accessor.view_full_keyed_ids(view()).count())
			.await,
	];

	counts.map(at!(0))
}
