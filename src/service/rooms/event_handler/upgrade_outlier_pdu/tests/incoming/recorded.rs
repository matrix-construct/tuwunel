//! Which accepted events record the room's state after them, beside the one
//! before them.
//!
//! An event's row names the state after it when that state is the one before it
//! with the event's own cell set. Each row is read as its event's write first
//! notifies, so a state recorded by a later write is missing there.

use std::sync::Arc;

use futures::TryFutureExt;
use ruma::{RoomId, room_id};
use serde_json::{from_value, json};
use tuwunel_core::{Result, config::Figment};
use tuwunel_database::keyval::KeyBuf;
use tuwunel_matrix::PduEvent;

use super::{
	Branch, SignedEvent, bob, branch, carol, member, message, open_room, remote, signed_opening,
	with_rules,
};
use crate::{
	Services,
	rooms::{
		short::{ShortEventId, ShortStateHash},
		state::event_row::State as EventState,
	},
	test_utils::{
		assert_appservice_state, event_state, fixture, leaves, one_write, receive, state_pointer,
		state_row_counts, with_field,
	},
};

/// The map an accepted event's write adds it to, by its ID.
///
/// A soft-failed event never enters it.
const PLACED: &str = "eventid_pduid";

/// An event's row, and the state its room's pointer names.
///
/// Both are read inside the event's write, as the event first notifies.
type AtWrite = (Option<EventState>, Option<ShortStateHash>);

/// A state event over the room's own state records its room's new state.
///
/// It follows the room's one leaf, so nothing resolves it with another branch. It
/// is dated before the rules it replaces, which a resolution of the two would
/// keep.
#[tokio::test]
async fn an_extending_event_records_the_state_after_it() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!extending:remote.example");
	let open = open_room(services, room).await?;
	let invite = open.rules("invite", &open.public, (4, 2))?;
	let before = state_pointer(services, room);
	let (row, pointer) = received(services, room, PLACED, invite).await?;

	assert!(pointer > before, "the change kept the room's state");
	assert_eq!(row, states(before, pointer), "the change with the states before and after it");

	Ok(())
}

/// A state event resolved beside another leaf records the resolved state only
/// when that is the state before the event with its cell set.
///
/// The invite rules meet a message, which sets no state, so their own state
/// stands. The knock rules are dated earlier and lose to them, so the row of the
/// knock rules names no state after it.
#[tokio::test]
async fn a_resolved_event_records_only_its_own_state() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!resolved:remote.example");
	let open = open_room(services, room).await?;
	let sent = message(room, bob(), &open.public, &open.auth.each_ref(), (4, 4));
	let sent = open.signed(sent)?;
	let invite = open.rules("invite", &open.public, (4, 10))?;
	let knock = open.rules("knock", &open.public, (4, 5))?;

	receive(services, remote(), room, sent).await?;

	let before = state_pointer(services, room);
	let (row, pointer) = received(services, room, PLACED, invite).await?;

	assert_eq!(leaves(services, room).await.len(), 2, "the message is no leaf beside it");
	assert!(pointer > before, "the first change kept the room's state");
	assert_eq!(row, states(before, pointer), "the first change with both its states");

	let (row, kept) = received(services, room, PLACED, knock).await?;

	assert_eq!(kept, pointer, "the older change moved the room's state");
	assert_eq!(row, states(before, None), "the older change with a state it did not set");

	Ok(())
}

/// An accepted event's appservice record names the room's state once its write
/// commits, whether or not the event moves it.
///
/// A message moves no state. The older of two changes of the join rules loses to
/// the newer, so the room's state is neither the one before the event nor the one
/// the event would set.
#[tokio::test]
#[tracing::instrument(level = "debug")]
async fn an_accepted_events_record_names_the_rooms_state() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!named:remote.example");
	let open = open_room(services, room).await?;
	let sent = message(room, bob(), &open.public, &open.auth.each_ref(), (4, 4));
	let sent = open.signed(sent)?;
	let invite = open.rules("invite", &open.public, (4, 10))?;
	let knock = open.rules("knock", &open.public, (4, 5))?;
	let (sent_id, knock_id) = (sent.0.clone(), knock.0.clone());

	receive(services, remote(), room, sent).await?;

	let before = state_pointer(services, room);

	assert!(before.is_some(), "the room has no state");
	assert_appservice_state(
		services,
		&sent_id,
		before,
		"the message's record names another state than the room's",
	)
	.await;

	receive(services, remote(), room, invite).await?;

	let (row, pointer) = received(services, room, PLACED, knock).await?;

	assert!(pointer > before, "the newer change kept the room's state");
	assert_eq!(row, states(before, None), "the older change set the room's state");
	assert_appservice_state(
		services,
		&knock_id,
		pointer,
		"the older change's record names another state than the room's",
	)
	.await;

	Ok(())
}

/// A state event the room's state already holds records that state, and its
/// write adds no state of its own.
///
/// The room's state is forced to hold the change of the join rules before the
/// change arrives, so resolving it changes nothing.
#[tokio::test]
async fn an_event_the_state_already_holds_records_that_state() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!kept:remote.example");
	let open = open_room(services, room).await?;
	let invite = open.rules("invite", &open.public, (4, 4))?;
	let before = state_pointer(services, room);
	let state = with_rules(services, room, &invite.0).await?;
	let state_lock = services.state.mutex.lock(room).await;

	services
		.state
		.force_state(room, &state, &state_lock)
		.await?;

	drop(state_lock);

	let forced = state_pointer(services, room);
	let state_rows = state_row_counts(services).await;
	let (row, pointer) = received(services, room, PLACED, invite).await?;

	assert!(forced > before, "the room's state was not forced");
	assert_eq!(pointer, forced, "the change moved the room's state");
	assert_eq!(row, states(before, forced), "the change with the state that holds it");
	assert_eq!(state_row_counts(services).await, state_rows, "a state added");

	Ok(())
}

/// Neither a soft-failed state event nor a message that takes up a soft-failed
/// branch records a state after it.
///
/// Carol's join follows the branch's public rules and fails against the room's,
/// so its write marks it and places nothing. Bob's message follows Dave's
/// soft-failed join, so the room's state is resolved for it, though it sets no
/// cell.
#[tokio::test]
async fn soft_failed_and_adopting_events_record_no_state_after_them() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!refused:remote.example");
	let Branch { auth, join, public, .. } = branch(services, room).await?;
	let (sign, _) = signed_opening(services, room)?;
	let refused = sign(member(room, carol(), &public, &[&auth[0], &public], (4, 12)))?;
	let adopting = sign(message(room, bob(), &join, &auth.each_ref(), (5, 20)))?;
	let refused = after(services, room, "softfailedeventids", refused).await?;

	assert_eq!(refused, None, "the soft-failed join with a state after it");

	let event = with_field(adopting.1.clone(), "event_id", json!(adopting.0));
	let event: PduEvent = from_value(event)?;

	assert!(
		services
			.event_handler
			.adopts_soft_failed(&event)
			.await?,
		"the message takes up no soft-failed event"
	);

	let adopting = after(services, room, PLACED, adopting).await?;

	assert_eq!(adopting, None, "the message with a state after it");

	Ok(())
}

/// Receives `event` as [`received`] does and returns the state its row names after
/// it.
///
/// A missing row fails the test. `None` means the row records no state after the
/// event.
async fn after(
	services: &Arc<Services>,
	room: &'static RoomId,
	marker: &'static str,
	event: SignedEvent,
) -> Result<Option<ShortStateHash>> {
	received(services, room, marker, event)
		.map_ok(|(row, _)| row.expect("the event has no row").after)
		.await
}

/// An event's write records the state before the event as the one after its
/// predecessor, on the predecessor's row.
///
/// The predecessor lost to newer join rules, so its own write recorded no state
/// after it. Both probes read both rows, so the predecessor's row written apart
/// from the event fails one of them.
#[tokio::test]
async fn an_event_records_the_state_after_its_predecessor() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!followed:remote.example");
	let open = open_room(services, room).await?;
	let invite = open.rules("invite", &open.public, (4, 10))?;
	let predecessor = open.rules("knock", &open.public, (4, 5))?;
	let event = open.rules("public", &predecessor.0, (5, 20))?;
	let predecessor_short = short_id(services, &predecessor).await?;
	let event_short = short_id(services, &event).await?;

	receive(services, remote(), room, invite).await?;

	let (row, _) = received(services, room, PLACED, predecessor).await?;
	let base = row.map(|row| row.before);

	assert_eq!(row, states(base, None), "the predecessor with a state after it");

	let event_id = event.0.clone();
	let predecessor_row = KeyBuf::from_slice(&predecessor_short.to_be_bytes());
	let rows = [
		(PLACED, KeyBuf::from_slice(event_id.as_bytes())),
		("shorteventid_shortstatehash", predecessor_row),
	];

	let received = receive(services, remote(), room, event).map_ok(drop);
	let seen = one_write(services, &rows, received, move |services| {
		let placed = services.db[PLACED].exists_blocking(event_id.as_bytes());
		let before = event_state(services, event_short).map(|row| row.before);

		placed.is_ok()
			&& before.is_some()
			&& event_state(services, predecessor_short) == states(base, before)
	})
	.await?;

	assert_eq!(seen, [Some(true); 2], "the predecessor's state after it outside the write");

	Ok(())
}

/// Receives `event` and reads what its write recorded, as the event first
/// notifies in the map `marker`.
///
/// Its row must read the same as it notifies itself, with the marker there, and
/// once the event is handled: it commits in the event's write and stays.
async fn received(
	services: &Arc<Services>,
	room: &'static RoomId,
	marker: &'static str,
	event: SignedEvent,
) -> Result<AtWrite> {
	let event_id = event.0.clone();
	let shorteventid = short_id(services, &event).await?;
	let rows = [
		(marker, KeyBuf::from_slice(event_id.as_bytes())),
		("shorteventid_shortstatehash", KeyBuf::from_slice(&shorteventid.to_be_bytes())),
	];

	let received = receive(services, remote(), room, event).map_ok(drop);
	let seen = one_write(services, &rows, received, move |services| {
		let marked = services.db[marker].exists_blocking(event_id.as_bytes());

		(
			marked.is_ok(),
			event_state(services, shorteventid),
			state_pointer(services, room),
		)
	})
	.await?;

	let (marked, row, pointer) = seen[0].expect("the event's write never notified");

	assert!(marked, "the event's marker does not read back");
	assert_eq!(seen[1], seen[0], "the event's row outside its write");
	assert_eq!(
		event_state(services, shorteventid),
		row,
		"the event's row changed after its write"
	);

	Ok((row, pointer))
}

async fn short_id(services: &Services, (event_id, _): &SignedEvent) -> Result<ShortEventId> {
	services
		.short
		.get_or_create_shorteventid(event_id)
		.await
}

/// The row of an event between two states, the one after it when recorded.
///
/// Every event of these tests has a state before it.
fn states(before: Option<ShortStateHash>, after: Option<ShortStateHash>) -> Option<EventState> {
	let before = before.expect("no state before the event");

	Some(EventState { before, after })
}
