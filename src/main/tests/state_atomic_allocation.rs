#![cfg(test)]

use futures::StreamExt;
use tuwunel_core::{
	Result,
	ruma::{
		CanonicalJsonObject, event_id,
		events::{StateEventType, TimelineEventType},
		room_id,
		serde::Raw,
		uint, user_id,
	},
};
use tuwunel_matrix::{EventTypeExt, PduEvent};
use tuwunel_service::Services;

use self::maintain::maintain;

#[path = "fixture/maintain.rs"]
mod maintain;

#[test]
fn a_staged_state_reads_back_at_its_handle() -> Result {
	// Prevent presence startup from consuming the global count under test.
	let options = ["presence.allow_local=false", "presence.allow_outgoing=false"];

	maintain("state-atomic-allocation", options, exercise)
}

async fn exercise(services: &Services) -> Result {
	let pdu = state_pdu()?;
	let state_lock = services.state.mutex.lock(&pdu.room_id).await;
	let prepared = services.state.prepare_local_state(&pdu).await?;

	let (txn, staged) = services
		.state
		.stage_local_state(services.db.txn(), &pdu.room_id, prepared, &state_lock)
		.await?;

	txn.execute();

	let snapshot_hash = staged.shortstatehash;

	drop(staged);
	drop(state_lock);

	assert!(
		services.globals.pending_count().is_empty(),
		"the stored state left a count permit pending"
	);

	let state = services
		.state_accessor
		.state_full_keyed_complete(snapshot_hash)
		.await?;

	let created = (StateEventType::RoomCreate.with_state_key(""), pdu.event_id);

	assert_eq!(state, [created], "the staged state is the event alone");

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
		sticky_unstable: None,
	})
}
