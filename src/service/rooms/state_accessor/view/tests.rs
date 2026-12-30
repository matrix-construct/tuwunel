use std::ops::Deref;

use futures::{StreamExt, TryFutureExt, TryStreamExt};
use ruma::{EventId, OwnedEventId, RoomId, event_id, events::StateEventType, user_id};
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
	test_utils::{failed_read, mixed_fixture, owned_id, pdu_json, with_state_key},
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
	let Some((fixture, mixed)) = mixed_fixture().await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let accessor = &services.state_accessor;
	let (alice, bob) = (user_id!("@alice:localhost"), user_id!("@bob:localhost"));
	let (member, topic) = (StateEventType::RoomMember, StateEventType::RoomTopic);
	let topic_a = event_id!("$topic_a");
	let read = async |view: &StateView, event_type, state_key| -> Result<Option<OwnedEventId>> {
		accessor
			.view_get(view, event_type, state_key)
			.map_ok(|pdu| owned_id(&pdu))
			.await
			.optional()
	};

	let cells = [
		(&StateEventType::RoomCreate, ""),
		(&topic, ""),
		(&member, alice.as_str()),
		(&StateEventType::RoomName, ""),
	];

	for (legacy, manifold) in mixed.legacy.into_iter().zip(mixed.manifold) {
		for (event_type, state_key) in cells {
			let expected = read(&legacy.into(), event_type, state_key).await?;
			let answer = read(&manifold.into(), event_type, state_key).await?;

			assert_eq!(answer, expected, "{event_type} {state_key:?} at {manifold}");
		}
	}

	let short = &services.short;
	let departed = short.get_shorteventid(&mixed.departure).await?;
	let sent = short.get_shorteventid(&mixed.message).await?;
	let departure = services
		.timeline
		.get_pdu(&mixed.departure)
		.await?;

	let message = services.timeline.get_pdu(&mixed.message).await?;
	let set_base = |base: ShortStateHash| {
		services.state.put_event_state((departed, base));
		services.state.put_event_state((sent, base));
	};

	let read_checked = async |view: &StateView| -> Result<_> {
		accessor
			.check_view_room(view, &mixed.room_id)
			.await?;

		let membership = read(view, &member, bob.as_str()).await?;
		let topic = read(view, &topic, "").await?;

		Ok((membership, topic))
	};

	for base in [mixed.legacy[0], mixed.manifold[0]] {
		set_base(base);

		let (built, view) = accessor
			.resolutions(accessor.state_after_event(&departure))
			.await;

		let view = view?;
		let (resolved, answers) = accessor.resolutions(read_checked(&view)).await;

		let expected = (Some(mixed.departure.clone()), Some(topic_a.to_owned()));
		let plain = accessor.state_after_event(&message).await?;
		let (plain_resolved, plain_topic) = accessor
			.resolutions(read(&plain, &topic, ""))
			.await;

		assert_eq!(answers?, expected, "the view over {base} reads its cell, then its base");
		assert_eq!(built, 1, "building the view over {base} resolves its route once");
		assert_eq!(resolved, 0, "the view over {base} carries its route to its reads");
		assert_eq!(plain, StateView::from(base), "a carried route makes no other view of {base}");
		assert_eq!(plain_topic?.as_deref(), Some(topic_a), "the topic at {base}");
		assert_eq!(plain_resolved, 0, "a message's view over {base} carries its route too");
	}

	let unresolved = StateView::from(mixed.manifold[0]);
	let (resolved, answer) = accessor
		.resolutions(read(&unresolved, &topic, ""))
		.await;

	assert_eq!(answer?.as_deref(), Some(topic_a), "the first state's topic");
	assert_eq!(resolved, 1, "a view built from a bare handle resolves it at the read");

	Ok(())
}

#[tokio::test]
async fn full_reads_route_by_meta_row() -> Result {
	let Some((fixture, mixed)) = mixed_fixture().await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let accessor = &services.state_accessor;

	for (legacy, manifold) in mixed.legacy.into_iter().zip(mixed.manifold) {
		let expected = reads(accessor, &legacy.into()).await?;
		let answer = reads(accessor, &manifold.into()).await?;

		assert_eq!(expected.pdus.len(), 7, "the snapshot {legacy} lost a cell: {expected:?}");
		assert_eq!(answer, expected, "the state at {manifold}");
	}

	let dave = store_dave(services, &mixed.room_id)?;
	let (legacy, manifold) = (mixed.legacy[0], mixed.manifold[0]);
	let base = reads(accessor, &legacy.into()).await?;
	let cells: [(&EventId, Option<&EventId>); 2] =
		[(&mixed.departure, Some(event_id!("$bob"))), (dave.event_id(), None)];

	for (event_id, replaced) in cells {
		let expected = overlaid_reads(services, event_id, legacy).await?;
		let answer = overlaid_reads(services, event_id, manifold).await?;
		let overlaid = base
			.pdus
			.iter()
			.map(Deref::deref)
			.filter(|&held| Some(held) != replaced)
			.chain([event_id])
			.sorted_unstable();

		assert!(
			expected.pdus.iter().eq(overlaid),
			"the view of {event_id} is not its base with its own cell set: {expected:?}"
		);

		assert_eq!(answer, expected, "the view of {event_id} over {manifold}");
	}

	let unresolved = StateView::from(manifold);

	assert_eq!(
		resolved_by_reads(accessor, &unresolved).await,
		[1; 4],
		"each read of a view built from a bare handle resolves it once"
	);

	Ok(())
}

/// Stores Dave's join as an event outside the mixed-route room's states.
///
/// Storing it interns nothing, so a view of it has a cell without a short key.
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

#[tokio::test]
async fn a_legacy_entry_is_replaced_by_its_short_key() -> Result {
	let Some((fixture, mixed)) = mixed_fixture().await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let bob = services
		.short
		.get_shortstatekey(&StateEventType::RoomMember, "@bob:localhost")
		.await?;

	// Bob's short key now reads back as another cell's key.
	services.db["shortstatekey_statekey"]
		.put(bob, (&StateEventType::RoomMember, "@mallory:localhost"));

	let view = overlaid_reads(services, &mixed.departure, mixed.legacy[0]).await?;

	assert_eq!(view.pdus.len(), 7, "the departure takes the place of Bob's join: {view:?}");

	Ok(())
}

#[tokio::test]
async fn a_strict_view_read_fails_whole_on_a_damaged_last_cell() -> Result {
	let Some((fixture, mixed)) = mixed_fixture().await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let accessor = &services.state_accessor;
	let handle = mixed.manifold[0];
	let last: MainKey<'_> = (&mixed.room_id, "org.example.cell", "a", Position(handle));

	services.db["roomcellposition_shorteventid"].insert(&serialize_key(last)?, [1_u8, 2, 3]);

	let read: Vec<_> = accessor
		.view_full_pdus_strict(handle.into())
		.map_ok(|pdu| owned_id(&pdu))
		.collect()
		.await;

	assert!(
		matches!(read.as_slice(), [Err(_)]),
		"a version with a damaged last cell is not one error: {read:?}"
	);

	Ok(())
}

#[tokio::test]
async fn a_routed_view_reads_on_its_route() -> Result {
	let Some((fixture, mixed)) = mixed_fixture().await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let accessor = &services.state_accessor;
	let (create, member) = (StateEventType::RoomCreate, StateEventType::RoomMember);
	let bare = StateView::from(mixed.manifold[0]);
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

	assert_eq!((resolved, again), (0, view), "a view that carries a route keeps it");

	let departure = services
		.timeline
		.get_pdu(&mixed.departure)
		.await?;

	let departed = accessor
		.state_after_event_interned(mixed.manifold[0], &departure)
		.await?;

	let departed = accessor.route_view(departed).await;
	let bob = accessor
		.view_get(&departed, &member, "@bob:localhost")
		.await?;

	assert_eq!(bob.event_id(), mixed.departure, "routing a view keeps its cell");

	services.manifold.meta_read.fail();

	let unrouted = accessor.route_view(bare.clone()).await;
	let read = accessor.view_get(&unrouted, &create, "").await;
	let refused = read
		.as_ref()
		.is_err_and(|error| error.to_string().eq(&failed_read().to_string()));

	assert_eq!(unrouted, bare, "a failed resolution keeps the view");
	assert!(refused, "a view whose base does not resolve answered {read:?}");

	Ok(())
}

/// A view sets its cell in the entries of its base, by the cell's own key.
///
/// Dave's key was never interned when his join's view is read, which leaves the
/// cell without a short key. The write path's view interns it.
#[tokio::test]
async fn a_views_cell_sets_its_key() -> Result {
	let Some((fixture, mixed)) = mixed_fixture().await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let accessor = &services.state_accessor;
	let base = mixed.legacy[0];
	let member = &StateEventType::RoomMember;
	let bob = (member.with_state_key("@bob:localhost"), event_id!("$bob").to_owned());
	let departed = (bob.0.clone(), mixed.departure.clone());
	let departure = services
		.timeline
		.get_pdu(&mixed.departure)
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

	let view = accessor
		.state_after_event_interned(base, &departure)
		.await?;

	let after = view.clone().apply_to_state(state.clone());
	let listed = view.apply_to_state(held.clone());

	assert_eq!(after.get(&bob.0), Some(&mixed.departure), "the map's holder is not replaced");
	assert_eq!(others(&after), others(&state), "the map's other cells changed");
	assert_eq!(listed.last(), Some(&departed), "the list's last entry is not the cell");
	assert!(listed.starts_with(&held), "the list lost an entry of its base: {listed:?}");

	let dave = store_dave(services, &mixed.room_id)?;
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
	let interned = services
		.short
		.get_shortstatekey(&dave_key.0, &dave_key.1)
		.await;

	assert!(interned.is_not_found(), "a read interned Dave's key");
	assert_eq!(
		after.get(&dave_key).map(Deref::deref),
		Some(dave_join),
		"a cell whose key was never interned is not set"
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

	assert_eq!(strict, pdus, "the strict read of {view} holds other events");
	assert_eq!(event_ids(&full), pdus, "the keyed read of {view} holds other events");
	assert_eq!(event_ids(&keyed_ids), pdus, "the keyed IDs of {view} are of other events");

	Ok(Reads { pdus, full, strict, keyed_ids })
}

fn event_ids(keyed: &[(TypeStateKey, OwnedEventId)]) -> Vec<OwnedEventId> {
	keyed
		.iter()
		.map(ref_at!(1))
		.cloned()
		.sorted_unstable()
		.collect()
}

/// Reads the view of an event whose own state is `base`.
///
/// The view carries its base's route, so none of its reads may resolve it again.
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
