//! The state resolved for an event whose prev is outside the timeline.
//!
//! It is kept in a memo for a retry of the event, and only where a retry would
//! read the memo. In every test the prev stays an outlier and no server answers a
//! fetch, so the state comes from the local walk or from the test.

use std::sync::atomic::Ordering::Relaxed;

use futures::StreamExt;
use ruma::{OwnedEventId, RoomId, room_id};
use tuwunel_core::{Error, Result, config::Figment, utils::result::NotFound};
use tuwunel_database::Deserialized;
use tuwunel_matrix::room::state::resolution::StateMap;

use super::{
	super::super::super::backoff::{Context, Disposition},
	OpenRoom, SignedEvent, open_room, remote,
	replaced::hold,
	with_rules,
};
use crate::{
	Service as _, Services,
	rooms::short::ShortStateHash,
	test_utils::{
		fixture, full_state, handle_map, receive, refuses, state_pointer, state_row_counts, text,
	},
};

type State = StateMap<OwnedEventId>;

/// The map of the cells stored beside a room's own states.
///
/// The fixture's room moves along its own states alone, so each row is one an
/// event over the outlier stored.
const SIDE: &str = "roomgroupcellposition_shorteventid";

/// A room that holds the creator's change of its join rules as an outlier.
///
/// The change's upgrade is suppressed for good, so an event following it cannot
/// have it placed first, and no fetch is answered.
struct Outlier<'a> {
	open: OpenRoom<'a>,

	/// The change's ID.
	change: OwnedEventId,

	/// The state after the change, the one before any event following it.
	after: State,
}

/// A fetched state is taken as the state before its event.
///
/// The local walk is off, so an event over the outlier needs a fetch: with no
/// server to ask it is refused, and with the state served it is accepted over
/// that state.
#[tokio::test]
async fn a_served_fetch_resolves_without_the_network() -> Result {
	let Some(fixture) = fixture(unresolved()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!served:remote.example");
	let outlier = outlier(services, room).await?;
	let (refused, event) = (outlier.follow(5)?, outlier.follow(6)?);
	let unserved = text(receive(services, remote(), room, refused).await);

	assert!(refuses(&unserved, "fetch cancelled"), "no fetch was asked for: {unserved:?}");

	serve(services, &outlier.after);

	let before = accepted_over(services, room, event).await?;

	assert_eq!(full_state(services, before).await?, outlier.after, "over another state");

	Ok(())
}

/// A retry of an event refused in its write reads the state its first attempt
/// resolved, and stores it no second time.
///
/// The state is written with the memo naming it ahead of the event's own write,
/// so it outlasts the refusal.
#[tokio::test]
async fn a_retry_reads_the_state_its_refused_attempt_memoized() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!retried:remote.example");
	let outlier = outlier(services, room).await?;
	let event = outlier.follow(5)?;

	refuse_write(services, &outlier, &event).await?;

	let memo = memo(services, &event.0).await?;

	assert_ne!(Some(memo), state_pointer(services, room), "the memo names the room's own state");
	assert_eq!(full_state(services, memo).await?, outlier.after, "the memo names another state");
	assert_eq!(rows(services, SIDE).await, 1, "the first attempt stored no state");

	let handles = rows(services, handle_map()).await;

	services
		.event_handler
		.clear_delivery_backoff(&event.0)
		.await;

	let before = accepted_over(services, room, event).await?;

	assert_eq!(before, memo, "the retry is over another state than the memo's");
	assert_eq!(rows(services, SIDE).await, 1, "the retry stored the state again");
	assert_eq!(
		rows(services, handle_map()).await,
		handles.saturating_add(1),
		"the retry named a state beside its room's next one"
	);

	Ok(())
}

/// An event refused in its write leaves neither a memo nor its state when a
/// retry would not read the memo.
///
/// The state is fetched, which is the only way to a memo with the local walk off.
/// Stored ahead of the refused write, it would stay with nothing to name it once a
/// retry stored its own.
#[tokio::test]
async fn a_refused_attempt_leaves_no_memo_that_no_retry_reads() -> Result {
	let Some(fixture) = fixture(unresolved()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!unread:remote.example");
	let outlier = outlier(services, room).await?;
	let event = outlier.follow(5)?;
	let state_rows = state_row_counts(services).await;

	serve(services, &outlier.after);
	refuse_write(services, &outlier, &event).await?;

	assert!(memo(services, &event.0).await.is_missing(), "a memo no retry reads");
	assert_eq!(state_row_counts(services).await, state_rows, "a state stored for no event");

	Ok(())
}

/// A configuration without the local walk.
///
/// A memo is read only ahead of the walk, so none is read under it either.
fn unresolved() -> Figment { Figment::new().merge(("federation.resolve_state_locally", false)) }

async fn outlier<'a>(services: &Services, room: &'a RoomId) -> Result<Outlier<'a>> {
	let open = open_room(services, room).await?;
	let change = open.rules("knock", &open.public, (4, 4))?;
	let after = with_rules(services, room, &change.0).await?;

	hold(services, room, &change).await?;

	services
		.event_handler
		.record_outcome(Context::Upgrade, &change.0, Disposition::Permanent);

	services.fetcher.interrupt().await;

	Ok(Outlier { open, change: change.0, after })
}

impl Outlier<'_> {
	/// Signs another change of the join rules, sent at `ts` after the outlier.
	///
	/// Two sent at different times are two events over the one state.
	fn follow(&self, ts: u64) -> Result<SignedEvent> {
		self.open.rules("invite", &self.change, (5, ts))
	}
}

fn serve(services: &Services, state: &State) {
	services
		.event_handler
		.fetched_state
		.set(state.clone())
		.expect("no state served yet");
}

/// Receives an event and returns the state its row names before it.
///
/// The event must be placed: a soft-failed one has a row too.
async fn accepted_over(
	services: &Services,
	room: &RoomId,
	event: SignedEvent,
) -> Result<ShortStateHash> {
	let event_id = event.0.clone();
	let placed = receive(services, remote(), room, event).await?;

	assert!(placed.is_some(), "the event is not accepted");

	services.state.pdu_shortstatehash(&event_id).await
}

/// Forces the room's next state position below its current one, so the write of
/// `event` is refused.
///
/// The refusal comes after the state before the event is settled, and leaves the
/// event without a row. The position must have been drawn for the event's own
/// write, and so not for the outlier's, which stays off the timeline.
async fn refuse_write(
	services: &Services,
	Outlier { open, change, .. }: &Outlier<'_>,
	event: &SignedEvent,
) -> Result {
	let position = &services.manifold.next_position;

	position.store(1, Relaxed);

	let error = receive(services, remote(), open.room, event.clone())
		.await
		.expect_err("a position that does not rise must refuse the write");

	let row = services.state.pdu_shortstatehash(&event.0).await;
	let placed = services.timeline.get_pdu_id(change).await;

	assert_eq!(position.load(Relaxed), 0, "the write drew no position");
	assert!(placed.is_missing(), "the outlier is placed");
	assert!(matches!(error, Error::InconsistentRoomState(..)), "refused by {error}");
	assert!(row.is_missing(), "the refused event has a row");

	Ok(())
}

async fn memo(services: &Services, event_id: &OwnedEventId) -> Result<ShortStateHash> {
	services.db["eventid_resolvedstate"]
		.get(event_id)
		.await
		.deserialized()
}

async fn rows(services: &Services, map: &str) -> usize {
	services.db[map].raw_keys().count().await
}
