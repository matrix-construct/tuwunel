//! A remote join adds up to two versions of the room's state.
//!
//! The response's state is one and the join's change to it another, each left out
//! when it changes nothing.

use std::iter::{empty, once};

use ruma::{RoomId, RoomVersionId, event_id, events::StateEventType, room_id};
use serde_json::{Value, to_value};
use tuwunel_core::{Result, config::Figment};
use tuwunel_matrix::EventTypeExt;

use super::{super::ingest_response, assert_joined_over, joined_states};
use crate::{
	Services,
	rooms::{short::ShortStateHash, state::event_row::State as EventState},
	test_utils::{
		alice, alice_join, assert_appservice_state, fixture, full_state, handle_map,
		manifold_rows, member_event, public_room, signed, state_pointer, timeline_room, versions,
	},
};

const CURRENT: &str = "roomcell_shorteventid";

/// A rejoin whose response names the room's own state adds the join's version
/// alone.
///
/// The join's row records the state the room had before it, not a copy.
#[tokio::test]
async fn a_rejoin_whose_response_equals_the_room_stages_one_version() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room_id = room_id!("!equal:localhost");
	let room = public_room(services, room_id)?;
	let join = alice_join(services, room_id, &room[0].0, &room[2].0)?;

	timeline_room(services, room_id, room.clone()).await?;

	let response = room.map(|(_, event)| event);
	let state = ingest_response(services, room_id, &[], &response).await?;
	let before = state_pointer(services, room_id).expect("the room has state");
	let held = versions(services, room_id).await?;

	assert_eq!(full_state(services, before).await?, state, "the response names another state");

	let row = joined_states(services, room_id, &state, join).await?;
	let after = state_pointer(services, room_id);
	let added = added_versions(services, room_id, &held).await?;

	assert!(after > Some(before), "the join kept the room's state");
	assert_eq!(row, EventState { before, after }, "the join's states");
	assert_eq!(added, Vec::from_iter(after), "the join added another version");

	Ok(())
}

/// Lists the versions a room has after the `held` ones it had.
async fn added_versions(
	services: &Services,
	room_id: &RoomId,
	held: &[ShortStateHash],
) -> Result<Vec<ShortStateHash>> {
	let versions = versions(services, room_id).await?;
	let added = versions
		.strip_prefix(held)
		.expect("the room lost a version it had");

	Ok(added.to_vec())
}

/// A join its response already holds adds the response's version alone.
///
/// The join's row names that version as the state before it and the one after it.
#[tokio::test]
async fn a_response_holding_the_join_stages_one_version() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room_id = room_id!("!holding:localhost");
	let [create, creator_join, rules] = public_room(services, room_id)?;
	let join = alice_join(services, room_id, &create.0, &rules.0)?;
	let response = [create.1, creator_join.1, rules.1, join.1.clone()];
	let state = ingest_response(services, room_id, &[], &response).await?;

	assert_eq!(state.len(), 4, "the response's join was not admitted");

	let EventState { before, after } = joined_states(services, room_id, &state, join).await?;

	assert_eq!(after, Some(before), "the join changed the state that holds it");
	assert_eq!(state_pointer(services, room_id), Some(before), "the room has another state");
	assert_eq!(versions(services, room_id).await?, [before], "the join added another version");

	Ok(())
}

/// A join over a response without the joiner replaces no state event, though this
/// server holds the joiner's leave.
///
/// The response's version removes the leave from the room's state, and the join's
/// `unsigned` names nothing it replaces.
#[tokio::test]
async fn a_rejoin_without_the_joiners_cell_replaces_no_state() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room_id = room_id!("!lacking:localhost");
	let [create, creator_join, rules] = public_room(services, room_id)?;
	let leave = member_event(room_id, alice(), "leave", &create.0, &rules.0);
	let leave = signed(services, &RoomVersionId::V11, leave)?;
	let leave_id = leave.0.clone();
	let join = alice_join(services, room_id, &create.0, &rules.0)?;
	let join_id = join.0.clone();
	let response = [create.1.clone(), creator_join.1.clone(), rules.1.clone()];

	timeline_room(services, room_id, [create, creator_join, rules, leave]).await?;

	let held = versions(services, room_id).await?;
	let tail = state_pointer(services, room_id).expect("the room has state");
	let tail = full_state(services, tail).await?;
	let member = StateEventType::RoomMember.with_state_key(alice().as_str());

	assert_eq!(tail.get(&member), Some(&leave_id), "the room does not hold the leave");

	let state = ingest_response(services, room_id, &[], &response).await?;
	let EventState { before, after } = joined_states(services, room_id, &state, join).await?;
	let added = added_versions(services, room_id, &held).await?;
	let recorded: Vec<_> = once(before).chain(after).collect();

	assert_eq!(added, recorded, "the join added other versions than its row records");
	assert_joined_over(services, room_id, state, alice(), &join_id).await?;

	let stored = services.timeline.get_pdu_json(&join_id).await?;
	let unsigned = &to_value(&stored)?["unsigned"];
	let replaced = ["replaces_state", "prev_content", "prev_sender"].map(|key| &unsigned[key]);

	assert_eq!(replaced, [&Value::Null; 3], "the join replaces the leave it does not follow");

	Ok(())
}

/// A remote join's appservice record names the join's own state, not the one its
/// response names.
///
/// The response leaves the joiner out, so the two states differ, and the room's
/// state is the join's once its write commits.
#[tokio::test]
#[tracing::instrument(level = "debug")]
async fn a_remote_join_names_the_state_it_leaves() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room_id = room_id!("!joined:localhost");
	let room = public_room(services, room_id)?;
	let join = alice_join(services, room_id, &room[0].0, &room[2].0)?;
	let join_id = join.0.clone();
	let response = room.map(|(_, event)| event);
	let state = ingest_response(services, room_id, &[], &response).await?;
	let EventState { before, after } = joined_states(services, room_id, &state, join).await?;

	assert!(after > Some(before), "the join set no state of its own");
	assert_eq!(state_pointer(services, room_id), after, "the room has another state");
	assert_appservice_state(
		services,
		&join_id,
		after,
		"the join's record names another state than its own",
	)
	.await;

	Ok(())
}

/// A room joined again after its purge starts a new chain of versions, over
/// nothing the old room left.
///
/// A walk that read the room's state before the purge stores the state it
/// resolved, beside its memo, once the purge is done. The join's write clears
/// those rows, and the only versions left are its own. A row's key ends in the
/// complement of its version's position, which tells an older row left behind.
#[tokio::test]
async fn a_purged_room_rejoins_with_a_fresh_chain() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let manifold = &services.manifold;
	let room_id = room_id!("!purged:localhost");
	let room = public_room(services, room_id)?;
	let join = alice_join(services, room_id, &room[0].0, &room[2].0)?;
	let join_id = join.0.clone();

	timeline_room(services, room_id, room.clone()).await?;

	let tail = state_pointer(services, room_id).expect("the room has state");
	let resolved = manifold
		.prepare_group(room_id, tail, empty())
		.await?;

	assert!(resolved.is_some(), "a state without cells is the room's own");

	let state_lock = services.state.mutex.lock(room_id).await;
	let force = false;

	services
		.delete
		.delete_room(room_id, force, state_lock)
		.await?;

	assert_eq!(state_pointer(services, room_id), None, "the purge left the pointer");

	let late = manifold.write_memo(resolved, tail, event_id!("$walked"));

	assert_eq!(versions(services, room_id).await?, [late], "the walk stored no version");

	let response = room.map(|(_, event)| event);
	let state = ingest_response(services, room_id, &[], &response).await?;
	let EventState { before, after } = joined_states(services, room_id, &state, join).await?;
	let recorded: Vec<_> = once(before).chain(after).collect();
	let rows = manifold_rows(services, room_id).await?;
	let oldest = rows
		.iter()
		.filter(|(map, ..)| ![handle_map(), CURRENT].contains(map))
		.filter_map(|(_, key, _)| key.last_chunk())
		.map(|stored| !u64::from_be_bytes(*stored))
		.min();

	assert_eq!(oldest, Some(before), "a row older than the join's first version");
	assert_eq!(versions(services, room_id).await?, recorded, "a version besides the join's two");
	assert_eq!(manifold.resolve(late).await?, None, "the walk's version still resolves");
	assert_joined_over(services, room_id, state, alice(), &join_id).await
}
