//! The state resolved for an event whose prev is outside the timeline.
//!
//! The prev stays an outlier and no server answers a fetch, so the state comes
//! from the test.

use ruma::{OwnedEventId, RoomId, room_id};
use tuwunel_core::{Result, config::Figment};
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
	test_utils::{fixture, full_state, receive, refuses, text},
};

type State = StateMap<OwnedEventId>;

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
