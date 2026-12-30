//! A forced state's membership replay commits in one write.
//!
//! Each probe checks the replay's other rows as soon as its watched row becomes
//! readable. The tests also watch the counter advance and hold a user's account
//! data lock to park the replay behind it.

use std::{
	pin::pin,
	sync::{Arc, OnceLock},
	time::Duration,
};

use futures::TryFutureExt;
use ruma::{
	EventId, OwnedEventId, RoomId, UserId, event_id,
	events::{
		GlobalAccountDataEventType, RoomAccountDataEventType, StateEventType,
		room::member::MembershipState,
	},
	room_id, uint, user_id,
};
use serde_json::{Value as JsonValue, json};
use tokio::time::timeout;
use tuwunel_core::{
	Result,
	config::Figment,
	utils::{BoolExt, IterStream, future::pending_after, u64_from_bytes},
};
use tuwunel_database::{keyval::KeyBuf, serialize_key};
use tuwunel_matrix::{EventTypeExt, PduCount, TypeStateKey, room::state::resolution::StateMap};

use super::Events;
use crate::{
	Services,
	rooms::{
		manifold::Change,
		short::{ShortEventId, ShortStateHash},
	},
	test_utils::{
		aggregate_count, alice, bob, bridge, direct, fixture, one_write, pdu_json,
		put_predecessor_data, readable, save_room_state, set_membership, store_cell, successor,
		with_state_key, write_holding,
	},
};

/// A test holding a user's lock lets the replay run this long, then counts it
/// as waiting for the lock.
const PARKED: Duration = Duration::from_millis(500);

/// A replay still running after this long counts as hung.
///
/// A replay waiting on a lock it holds itself never returns, so the test of a
/// member named twice needs a deadline to fail rather than hang.
const HUNG: Duration = Duration::from_secs(10);

type State = StateMap<OwnedEventId>;
type Cell = (TypeStateKey, OwnedEventId);

/// A member event [`stored_member`] stores: `user_id`'s, in `room_id`, under
/// the state key `cell`.
///
/// `user_id` is the event's own state key, while `cell` keys its entry in the
/// snapshot.
struct Stored<'a> {
	room_id: &'a RoomId,
	user_id: &'a UserId,
	membership: &'a str,
	event_id: &'a EventId,
	cell: &'a str,
}

/// A replay of a join and a leave commits both members' rows, the room's
/// rebuilt counts and its state pointer in one write.
///
/// At its row's first notification, each probe checks Alice's and Carol's
/// joins, Bob's departure in place of his join, the joined count at two and the
/// pointer, which the room lacked and which keeps the value a probe first saw,
/// so any of them committed in a write of its own fails a probe. The count goes from one before the replay to two, so a
/// count read outside the replay's write fails it too.
#[tokio::test]
async fn a_replay_commits_its_members_and_counts_in_one_write() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	set_membership(services, room(), bob(), MembershipState::Join).await?;

	let joined = member(services, room(), alice(), "join").await?;
	let left = member(services, room(), bob(), "leave").await?;
	let also_joined = member(services, room(), carol(), "join").await?;
	let state = [joined, left, also_joined].into();
	let room_key = || KeyBuf::from_slice(room().as_bytes());
	let rows = [
		("roomuserid_joined", serialize_key((room(), alice()))?),
		("roomuserid_leftcount", serialize_key((room(), bob()))?),
		("roomid_joinedcount", room_key()),
		("roomid_shortstatehash", room_key()),
	];

	let pointer = services.db["roomid_shortstatehash"].get_blocking(room());

	assert!(pointer.is_err(), "the room has a state already");

	let named = Arc::new(OnceLock::new());
	let probed = named.clone();
	let forced = force(services, room(), &state);
	let seen = one_write(services, &rows, forced, move |services| {
		readable(services, "roomuserid_joined", (room(), alice()))
			&& readable(services, "roomuserid_joined", (room(), carol()))
			&& readable(services, "roomuserid_leftcount", (room(), bob()))
			&& !readable(services, "roomuserid_joined", (room(), bob()))
			&& aggregate_count(services, "roomid_joinedcount", room()) == Some(2)
			&& points_at(services, room(), &probed)
	})
	.await?;

	let (pointer, current) = current_state(services, room()).await?;

	assert_eq!(seen, [Some(true); 4], "a replayed row outside the replay's write");
	assert_eq!(named.get(), Some(&pointer), "the pointer moved after the write");
	assert_eq!(current, state, "the forced state installed");

	Ok(())
}

/// A replay whose second member's departure cannot be read takes no count and
/// writes neither member nor the room's pointer.
///
/// Alice's join comes first and prepares cleanly, so a replay that wrote each
/// member as it went would leave her row behind.
#[tokio::test]
async fn a_failed_preparation_takes_no_count_and_writes_nothing() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let kept = member(services, room(), carol(), "join").await?;
	let pointer = install(services, room(), kept).await?;

	services.db["roomuserid_leftcount"].insert(&serialize_key((room(), bob()))?, b"bad");

	let state = join_and_leave(services).await?;
	let dispatched = services.globals.pending_count().end;
	let forced = force(services, room(), &state).await;

	assert!(forced.is_err(), "an unreadable departure refuses the replay");
	assert_eq!(services.globals.pending_count().end, dispatched, "the replay took a count");
	assert!(!readable(services, "roomuserid_joined", (room(), alice())), "a member written");
	assert_eq!(aggregate_count(services, "roomid_joinedcount", room()), None, "counts written");

	let current = services
		.state
		.get_room_shortstatehash(room())
		.await?;

	assert_eq!(current, pointer, "the pointer moved");

	Ok(())
}

/// A forced state whose added cells name no member still rebuilds the room's
/// counts and moves its pointer in one write, then drops the room's cached
/// appservice answers and queues the room for the sticky re-weigh.
///
/// The bridge first caches that it has no member in the room. Recording its
/// user's join without a recount then leaves both the joined count and the
/// cached answer stale, so only a force that recounts and forgets with no
/// member to replay corrects both.
#[tokio::test]
async fn a_forced_state_without_members_rebuilds_the_aggregate() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let cache = &services.state_cache;
	let bridged = user_id!("@bridged_a:localhost");
	let appservice = bridge()?;

	assert!(
		cache
			.appservice_in_room(room(), &appservice)
			.await
			.is_false(),
		"a bridged member already"
	);

	cache.mark_as_joined(bridged, room(), PduCount::Normal(1));
	services.db["roomid_version"].insert(room(), b"10");

	let state = [topic(services).await?].into();
	let room_key = || KeyBuf::from_slice(room().as_bytes());
	let rows = [
		("roomid_joinedcount", room_key()),
		("roomid_shortstatehash", room_key()),
		("roomid_version", room_key()),
	];

	let pointer = services.db["roomid_shortstatehash"].get_blocking(room());

	assert!(pointer.is_err(), "the room has a state already");

	let named = Arc::new(OnceLock::new());
	let probed = named.clone();
	let forced = force(services, room(), &state);
	let seen = one_write(services, &rows, forced, move |services| {
		aggregate_count(services, "roomid_joinedcount", room()) == Some(1)
			&& points_at(services, room(), &probed)
			&& services.db["roomid_version"]
				.get_blocking(room())
				.is_err()
	})
	.await?;

	let (pointer, current) = current_state(services, room()).await?;

	assert_eq!(
		seen,
		[Some(true); 3],
		"the counts, the pointer or the version's removal outside the force's write"
	);

	assert_eq!(named.get(), Some(&pointer), "the pointer moved after the write");
	assert_eq!(current, state, "the forced state installed");

	assert!(
		cache
			.appservice_in_room(room(), &appservice)
			.await,
		"the cached answer kept"
	);

	let queued: Vec<_> = services.sticky.take_queued().collect();

	assert_eq!(queued, [room().to_owned()], "the room not queued once");

	Ok(())
}

/// The replay's first count stays unretired until its write is visible.
///
/// Later members take later counts, dropped as taken. Readers that follow the
/// retired frontier cannot pass the replay's rows while the first is held.
#[tokio::test]
async fn the_first_count_is_held_until_the_replay_commits() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	set_membership(services, room(), bob(), MembershipState::Join).await?;

	let state = join_and_leave(services).await?;
	let first = services
		.globals
		.pending_count()
		.end
		.saturating_add(1);

	let rows = [("roomuserid_joined", serialize_key((room(), alice()))?)];
	let forced = force(services, room(), &state);
	let seen = one_write(services, &rows, forced, move |services| {
		let globals = &services.globals;

		globals.pending_count().end >= first && !globals.count_retired(first)
	})
	.await?;

	assert_eq!(seen, [Some(true)], "the first count retired before the replay's write");
	assert!(services.globals.count_retired(first), "the first count retires once it is done");

	Ok(())
}

/// A replay leaves out the member its event names, and prepares the rest.
///
/// The append applies Alice's transition at the event's own count, while
/// Carol's still needs the replay.
#[tokio::test]
async fn a_replay_leaves_out_the_member_its_event_names() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let joined = member(services, room(), alice(), "join").await?;
	let also_joined = member(services, room(), carol(), "join").await?;
	let events = added(services, &[joined, also_joined].into()).await?;
	let replay = services
		.state
		.prepare_replay(room(), &events, Some(alice()))
		.await?;

	let members: Vec<_> = replay
		.members
		.iter()
		.map(|member| member.transition.user_id())
		.collect();

	assert_eq!(members, [carol()], "the event's own member is replayed");

	Ok(())
}

/// A replay's joins count a join of a member not joined and a departure of one
/// joined, and nothing for a member whose standing stays.
///
/// Alice's join is the event's own, which the replay leaves out but the joins
/// still count. Alice and Bob cancel in the total, so the per-user checks
/// establish who changed.
#[tokio::test]
async fn a_replays_joins_count_the_members_it_changes() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	set_membership(services, room(), bob(), MembershipState::Join).await?;
	set_membership(services, room(), carol(), MembershipState::Join).await?;

	let joined = member(services, room(), alice(), "join").await?;
	let left = member(services, room(), bob(), "leave").await?;
	let kept = member(services, room(), carol(), "join").await?;
	let events = added(services, &[joined, left, kept].into()).await?;
	let state = &services.state;
	let replay = state
		.prepare_replay(room(), &events, Some(alice()))
		.await?;

	let joins = state
		.replay_joins(&replay, &events, Some(alice()))
		.await;

	let made_joined: Vec<_> = joins.joined().collect();

	assert_eq!(made_joined, [alice()], "only the member not joined is made joined");
	assert!(joins.changes(alice()), "the event's own member counts");
	assert!(joins.changes(bob()), "the joined member leaving is changed");
	assert!(!joins.changes(carol()), "a member staying joined changes nothing");
	assert_eq!(joins.count(uint!(2)), uint!(2), "one join and one departure");

	Ok(())
}

/// A leave over a recorded departure keeps the departure's position and takes
/// no count.
///
/// Taking and discarding a count would advance the counter while leaving the
/// stored departure position unchanged, so both are checked.
#[tokio::test]
async fn a_recorded_departure_takes_no_count() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	set_membership(services, room(), bob(), MembershipState::Join).await?;
	set_membership(services, room(), bob(), MembershipState::Leave).await?;

	let cache = &services.state_cache;
	let departed = cache.get_departure_count(room(), bob()).await?;
	let state = leave(services).await?;
	let dispatched = services.globals.pending_count().end;

	force(services, room(), &state).await?;

	assert_eq!(services.globals.pending_count().end, dispatched, "the departure took a count");
	assert_eq!(cache.get_departure_count(room(), bob()).await?, departed, "the position moved");

	Ok(())
}

/// A leave over a departure from a room the member forgot takes no count
/// either.
///
/// The departure keeps its position and its forgotten marker; the replay writes
/// nothing of it.
#[tokio::test]
async fn a_forgotten_departure_takes_no_count() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let cache = &services.state_cache;

	set_membership(services, room(), bob(), MembershipState::Join).await?;
	set_membership(services, room(), bob(), MembershipState::Leave).await?;
	cache.forget(room(), bob()).await?;

	let departed = cache.get_departure_count(room(), bob()).await?;
	let state = leave(services).await?;
	let dispatched = services.globals.pending_count().end;

	force(services, room(), &state).await?;

	assert_eq!(services.globals.pending_count().end, dispatched, "the departure took a count");
	assert_eq!(cache.get_departure_count(room(), bob()).await?, departed, "the position moved");
	assert!(cache.is_forgotten(bob(), room()).await?, "the forgotten marker lost");

	Ok(())
}

/// Both first joins into a successor copy their predecessor account data.
///
/// The replay waits for Alice's lock while a client writes her `m.direct`
/// listing, then adds the successor room to that listing, keeping the client's
/// entry. It takes no count before the copies are read.
#[tokio::test]
async fn a_replay_copies_each_first_join_beside_a_client_write() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (new, old) = (room_id!("!new:localhost"), room_id!("!old:localhost"));
	let create = successor(services, new, event_id!("$new-create"), old).await?;

	put_predecessor_data(services, old, alice()).await?;
	put_predecessor_data(services, old, carol()).await?;

	let state = [
		create,
		member(services, new, alice(), "join").await?,
		member(services, new, carol(), "join").await?,
	];

	let state = saved(services, new, state.into()).await?;

	let dispatched = services.globals.pending_count().end;
	let updating = services.account_data.lock(alice()).await;
	let forced = force(services, new, &state);
	let mut forced = pin!(forced);

	assert!(pending_after(PARKED, forced.as_mut()).await, "the replay waits for the lock");
	assert_eq!(services.globals.pending_count().end, dispatched, "a count before the copies");

	let bob_key = bob().as_str();
	let listing = json!({ bob_key: [old], "@dave:localhost": ["!dm:localhost"] });
	let client = json!({ "type": "m.direct", "content": listing });
	let kind = GlobalAccountDataEventType::Direct;

	write_holding(services, updating, alice(), &kind, &client).await?;
	forced.await?;

	for user_id in [alice(), carol()] {
		let tags: JsonValue = services
			.account_data
			.get_room(new, user_id, RoomAccountDataEventType::Tag)
			.await?;

		assert_eq!(tags["content"], json!({ "tags": { "u.work": {} } }), "{user_id}'s tags");
		assert_eq!(
			direct(services, user_id).await?[bob_key],
			json!([old, new]),
			"{user_id} listed"
		);
	}

	let listed = direct(services, alice()).await?;

	assert_eq!(listed["@dave:localhost"], json!(["!dm:localhost"]), "the client's write kept");

	Ok(())
}

/// A state naming one member in two cells replays neither of them.
///
/// Both are first joins into a successor, so each plans copies under the
/// member's lock; a replay applying both would wait on the lock it holds.
/// Only damaged short IDs give a state two cells for one member.
#[tokio::test]
async fn a_member_named_twice_keeps_its_membership() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (new, old) = (room_id!("!new:localhost"), room_id!("!old:localhost"));
	let create = successor(services, new, event_id!("$new-create"), old).await?;

	put_predecessor_data(services, old, alice()).await?;

	let again = Stored {
		room_id: new,
		user_id: alice(),
		membership: "join",
		event_id: event_id!("$alice-join-again:localhost"),
		cell: "@alice-again:localhost",
	};

	let state = [
		create,
		member(services, new, alice(), "join").await?,
		stored_member(services, again).await?,
	]
	.into();

	let forced = timeout(HUNG, force(services, new, &state)).await;

	assert!(matches!(forced, Ok(Ok(()))), "the replay did not finish: {forced:?}");
	assert!(!readable(services, "roomuserid_joined", (new, alice())), "a join applied");

	Ok(())
}

/// A member event that cannot be read refuses the replay.
///
/// The failed read is the event's own; nothing of the replay is written, so no
/// member's row, no rebuilt counts and no new pointer.
#[tokio::test]
async fn an_unreadable_member_event_refuses_the_replay() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let kept = member(services, room(), carol(), "join").await?;
	let pointer = install(services, room(), kept).await?;
	let state = [
		member(services, room(), alice(), "join").await?,
		member(services, room(), bob(), "join").await?,
	];

	let unreadable = member_event(alice(), "join")?;

	services.db["eventid_outlierpdu"].insert(unreadable.as_bytes(), b"{");

	let state = saved(services, room(), state.into()).await?;
	let dispatched = services.globals.pending_count().end;
	let forced = force(services, room(), &state).await;

	assert!(forced.is_err(), "an unreadable member event refuses the replay");
	assert_eq!(services.globals.pending_count().end, dispatched, "the replay took a count");

	for user_id in [alice(), bob()] {
		assert!(!readable(services, "roomuserid_joined", (room(), user_id)), "{user_id} written");
	}

	assert_eq!(aggregate_count(services, "roomid_joinedcount", room()), None, "counts written");

	let current = services
		.state
		.get_room_shortstatehash(room())
		.await?;

	assert_eq!(current, pointer, "the pointer moved");

	Ok(())
}

/// A non-member event that cannot be read is skipped.
///
/// Its cell's state key tells it is not a member's; the member beside it is
/// replayed and the state installs.
#[tokio::test]
async fn an_unreadable_non_member_event_is_skipped() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let topic_id = event_id!("$topic:localhost");
	let content = json!({ "topic": "unread" });
	let topic = pdu_json(topic_id, room(), alice(), "m.room.topic", &content);
	let topic = with_state_key(topic, "");
	let kind = StateEventType::RoomTopic;
	let joined = member(services, room(), alice(), "join").await?;
	let unread = store_cell(services, kind, "", topic_id, topic).await?;

	services.db["eventid_outlierpdu"].insert(topic_id.as_bytes(), b"{");

	let state = [joined, unread].into();

	force(services, room(), &state).await?;

	assert!(readable(services, "roomuserid_joined", (room(), alice())), "the member skipped");
	assert_eq!(current_state(services, room()).await?.1, state, "the state not installed");

	Ok(())
}

/// A readable member event replays regardless of its cell's key.
///
/// The replay checks the key only when it cannot read the event.
#[tokio::test]
async fn a_member_event_under_another_cell_replays() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let joined = short_member(services, alice(), "join").await?;
	let topic = StateEventType::RoomTopic.with_state_key("");
	let changes = [(topic, Some(joined))];
	let events = services
		.state
		.replay_events(changes.iter().try_stream())
		.await?;

	let expected = member_event(alice(), "join")?;

	assert!(holds_only(&events, &expected), "the member event is not read");

	Ok(())
}

/// The replay skips a member's removed cell, alone or ahead of another change.
///
/// A removed cell names no event, and a read of one would refuse the replay.
#[tokio::test]
async fn a_removed_member_cell_replays_nothing() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let joined = short_member(services, carol(), "join").await?;
	let cell = |user_id: &UserId| StateEventType::RoomMember.with_state_key(user_id.as_str());
	let changes = [(cell(alice()), None), (cell(carol()), Some(joined))];
	let replayed = async |changes: &[Change]| {
		services
			.state
			.replay_events(changes.iter().try_stream())
			.await
			.expect("the removed cell is not read")
	};

	let nothing = replayed(&changes[..1]).await;
	let events = replayed(&changes).await;
	let expected = member_event(carol(), "join")?;

	assert!(nothing.0.is_empty(), "the removed cell replays an event");
	assert!(holds_only(&events, &expected), "not the added cell alone");

	Ok(())
}

/// A member the new state drops keeps the membership it had.
///
/// The new state holds no event of Bob's in place of his join, so the replay
/// has no transition of his to apply.
#[tokio::test]
async fn a_removed_member_keeps_its_membership() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let joined = [member(services, room(), bob(), "join").await?].into();

	force(services, room(), &joined).await?;

	assert!(readable(services, "roomuserid_joined", (room(), bob())), "the join replayed");

	let replaced = [member(services, room(), alice(), "join").await?].into();

	force(services, room(), &replaced).await?;

	assert!(readable(services, "roomuserid_joined", (room(), alice())), "the join replayed");
	assert!(
		readable(services, "roomuserid_joined", (room(), bob())),
		"the dropped member left"
	);

	Ok(())
}

/// A forced state replays only the members it adds to the room's state.
///
/// Carol's join is in the room's state already, so it keeps the position it was
/// recorded at; a replay of the whole state would record her as joined anew.
#[tokio::test]
async fn a_member_the_room_holds_is_not_replayed() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let cache = &services.state_cache;
	let held = member(services, room(), carol(), "join").await?;
	let added = member(services, room(), alice(), "join").await?;

	force(services, room(), &[held.clone()].into()).await?;

	let position = cache.get_joined_count(room(), carol()).await?;

	force(services, room(), &[held, added].into()).await?;

	assert!(readable(services, "roomuserid_joined", (room(), alice())), "the added member");
	assert_eq!(cache.get_joined_count(room(), carol()).await?, position, "the held one moved");

	Ok(())
}

/// A replay drops the room's cached appservice answers once it commits.
///
/// The bridge's answer for the room is cached as no member before the replay
/// joins one of its users, and reads yes after.
#[tokio::test]
async fn a_replay_drops_the_rooms_cached_appservice_answers() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let cache = &services.state_cache;
	let bridged = user_id!("@bridged_a:localhost");
	let appservice = bridge()?;

	assert!(
		cache
			.appservice_in_room(room(), &appservice)
			.await
			.is_false(),
		"a bridged member already"
	);

	let state = [member(services, room(), bridged, "join").await?].into();

	force(services, room(), &state).await?;

	assert!(
		cache
			.appservice_in_room(room(), &appservice)
			.await,
		"the cached answer kept"
	);

	Ok(())
}

async fn join_and_leave(services: &Services) -> Result<State> {
	let joined = member(services, room(), alice(), "join").await?;
	let left = member(services, room(), bob(), "leave").await?;

	saved(services, room(), [joined, left].into()).await
}

async fn leave(services: &Services) -> Result<State> {
	let left = member(services, room(), bob(), "leave").await?;

	saved(services, room(), [left].into()).await
}

/// Stores a topic of [`room`] as an outlier, returning its state entry.
///
/// A state holding it changes the room's state without naming a member, so its
/// replay stages nothing.
async fn topic(services: &Services) -> Result<Cell> {
	let kind = StateEventType::RoomTopic;
	let event_id = event_id!("$topic:localhost");
	let content = json!({ "topic": "forced" });
	let pdu = with_state_key(pdu_json(event_id, room(), alice(), &kind, &content), "");

	store_cell(services, kind, "", event_id, pdu).await
}

async fn short_member(
	services: &Services,
	user_id: &UserId,
	membership: &str,
) -> Result<ShortEventId> {
	let (_, event_id) = member(services, room(), user_id, membership).await?;

	services.short.get_shorteventid(&event_id).await
}

fn holds_only(events: &Events, event_id: &EventId) -> bool {
	events
		.0
		.iter()
		.map(|event| &event.event_id)
		.eq([event_id])
}

/// Stores `user_id`'s member event in `room_id` as an outlier, returning its
/// state entry.
async fn member(
	services: &Services,
	room_id: &RoomId,
	user_id: &UserId,
	membership: &str,
) -> Result<Cell> {
	let event_id = member_event(user_id, membership)?;
	let stored = Stored {
		room_id,
		user_id,
		membership,
		event_id: &event_id,
		cell: user_id.as_str(),
	};

	stored_member(services, stored).await
}

/// Names the member event [`member`] stores, so a test can reach the stored
/// event itself.
///
/// The ID depends on the user and the membership alone, the same in any room.
fn member_event(user_id: &UserId, membership: &str) -> Result<OwnedEventId> {
	let localpart = user_id.localpart();

	EventId::parse(format!("${localpart}-{membership}:localhost")).map_err(Into::into)
}

/// Stores a member event for its user as an outlier under the state key `cell`,
/// returning its state entry.
///
/// A `cell` other than the user's own keys the entry under a mismatched state
/// key; beside the user's ordinary entry, the state then names the user twice,
/// as damaged short IDs would.
async fn stored_member(
	services: &Services,
	Stored {
		room_id,
		user_id,
		membership,
		event_id,
		cell,
	}: Stored<'_>,
) -> Result<Cell> {
	let kind = StateEventType::RoomMember;
	let content = json!({ "membership": membership });
	let pdu = pdu_json(event_id, room_id, user_id, &kind, &content);
	let pdu = with_state_key(pdu, user_id.as_str());

	store_cell(services, kind, cell, event_id, pdu).await
}

async fn added(services: &Services, state: &State) -> Result<Events> {
	let state = services
		.state_compressor
		.compress_state_map(state)
		.await?;

	services.state.replay_added(&state).await
}

async fn install(services: &Services, room_id: &RoomId, cell: Cell) -> Result<ShortStateHash> {
	let state = services
		.state_compressor
		.compress_state_map(&[cell].into())
		.await?;

	save_room_state(services, room_id, state).await
}

/// Saves `state` before a test measures the replay that forces it, returning it.
///
/// Saving a new state advances the counter, so a test that reads the counter
/// around the force would count the save as the replay's.
async fn saved(services: &Services, room_id: &RoomId, state: State) -> Result<State> {
	let compressed = services
		.state_compressor
		.compress_state_map(&state)
		.await?;

	services
		.state_compressor
		.save_state(room_id, compressed)
		.await?;

	Ok(state)
}

async fn force(services: &Services, room_id: &RoomId, state: &State) -> Result {
	let state_lock = services.state.mutex.lock(room_id).await;

	services
		.state
		.force_state(room_id, state, &state_lock)
		.await
}

/// Checks that the room's pointer names the state the first probe found there.
///
/// The caller compares `named` with the pointer once the write is done, so a
/// pointer corrected by a later write fails the test.
fn points_at(services: &Services, room_id: &RoomId, named: &OnceLock<ShortStateHash>) -> bool {
	// A write's probe cannot await, so the pointer is read blocking.
	services.db["roomid_shortstatehash"]
		.get_blocking(room_id)
		.and_then(|pointer| u64_from_bytes(&pointer))
		.is_ok_and(|pointer| *named.get_or_init(|| pointer) == pointer)
}

async fn current_state(services: &Services, room_id: &RoomId) -> Result<(ShortStateHash, State)> {
	let pointer = services
		.state
		.get_room_shortstatehash(room_id)
		.await?;

	services
		.state_accessor
		.state_full_keyed_complete(pointer)
		.map_ok(|state| (pointer, state.into_iter().collect()))
		.await
}

fn room() -> &'static RoomId { room_id!("!replay:localhost") }

fn carol() -> &'static UserId { user_id!("@carol:localhost") }
