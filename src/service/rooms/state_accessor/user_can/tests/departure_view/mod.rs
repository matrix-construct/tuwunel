//! Tests the state a departed member reads through a view.
//!
//! Each departure's own snapshot is stored without the departure applied, so
//! every answer is derived on the read. The expected states are the fixtures'
//! own lists of events, never read back from the store.

use std::sync::Arc;

use futures::{FutureExt, StreamExt, TryFutureExt, TryStreamExt, future::join_all};
use ruma::{
	EventId, OwnedEventId, RoomId, UserId, event_id,
	events::{StateEventType, room::member::MembershipState},
	room_id, user_id,
};
use serde_json::json;
use tuwunel_core::{
	Result, config::Figment, implement, itertools::Itertools, utils::result::NotFound,
};
use tuwunel_matrix::{Event, PduCount};

use super::{outlier, set_memberships, store_messages, store_state};
use crate::{
	Services,
	rooms::{short::ShortStateHash, state_accessor::StateView},
	test_utils::{
		compress_state, fixture, pdu_json, phased_fixture, save_event_state, save_room_state,
		with_state_key,
	},
};

/// One state entry as the tests compare it.
///
/// The type and state key name the cell, and the event ID is the event
/// holding it.
type Entry = (String, String, OwnedEventId);

/// A state's entries, sorted.
///
/// Sorting makes a comparison independent of the order a read emits entries
/// in, while an entry emitted twice still shows twice.
type Entries = Vec<Entry>;

/// The maps a read that stored its answer, or interned a key, would grow.
///
/// Their row counts, taken before and after the reads, must not change.
const WRITTEN: [&str; 8] = [
	"statehash_shortstatehash",
	"shortstatehash_statediff",
	"shortstatehash_statemeta",
	"roomcellposition_shorteventid",
	"roomgroupcellposition_shorteventid",
	"roomposition_changedcells",
	"statekey_shortstatekey",
	"shortstatekey_statekey",
];

/// A room where a member is kicked, beside a later fork that missed the kick.
///
/// Every test seeds it the same way, so the ids are fixed.
struct Fork {
	room: &'static RoomId,
	owner: &'static UserId,
	member: &'static UserId,
	create: &'static EventId,
	topic: &'static EventId,
	join: &'static EventId,
	kick: &'static EventId,
}

/// The fork's snapshots a departure must not read.
///
/// Reading either would mean the departure was not applied to its own snapshot.
struct Snapshots {
	/// The room's current state, which holds the kick and a later name.
	current: ShortStateHash,

	/// The snapshot of the message after the kick: the join and a later topic.
	positional: ShortStateHash,
}

/// A departed member reads the state after their own leave event.
///
/// The message accepted after the kick inherits the join and a later topic from
/// its own ancestors, as a remote event's snapshot would. The room is renamed
/// after that message. The member reads the kick itself, the earlier topic and
/// no name, and a token from before the kick still reads the state at that
/// position. Once the member forgets the room, they read neither the current
/// state nor the state after a later token.
#[tokio::test]
async fn departed_member_reads_the_state_after_their_leave_event() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (fork, snapshots) = seed_fork(services).await?;
	let accessor = &services.state_accessor;
	let visible = accessor
		.user_visible_state(fork.member, fork.room, None)
		.await?
		.expect("departed member may read state");

	let membership = accessor
		.view_get(&visible, &StateEventType::RoomMember, fork.member.as_str())
		.await?;

	let topic = accessor
		.view_get(&visible, &StateEventType::RoomTopic, "")
		.await?;

	let name = accessor
		.view_get(&visible, &StateEventType::RoomName, "")
		.await
		.optional()?;

	assert_eq!(membership.event_id(), fork.kick);
	assert_eq!(topic.event_id(), fork.topic);
	assert!(name.is_none(), "a departed member reads a later name");
	assert_ne!(visible, StateView::from(snapshots.current));
	assert_ne!(visible, StateView::from(snapshots.positional));

	let later = accessor
		.user_visible_state(fork.member, fork.room, Some(PduCount::Normal(6)))
		.await?;

	let earlier = accessor
		.user_visible_state(fork.member, fork.room, Some(PduCount::Normal(3)))
		.await?;

	let at_kick = services
		.state
		.pdu_shortstatehash(fork.kick)
		.await?;

	assert_eq!(later, Some(visible), "a later token reads past the kick");
	assert_eq!(earlier, Some(at_kick.into()), "an earlier token reads past its position");
	assert!(
		accessor
			.user_can_see_state_events(fork.member, fork.room)
			.await
	);

	services
		.state_cache
		.forget(fork.room, fork.member)
		.await?;

	let forgotten = accessor
		.user_visible_state(fork.member, fork.room, None)
		.await?;

	let later = accessor
		.user_visible_state(fork.member, fork.room, Some(PduCount::Normal(6)))
		.await?;

	assert_eq!(forgotten, None, "a forgotten member reads current state");
	assert_eq!(later, None, "a forgotten member reads state after a later token");

	Ok(())
}

/// Every read of a departure's view gives the state after it, and none writes.
///
/// The state after the kick was never stored. Each point read returns its
/// expected entry, and the full reads and the helper applied to the base's
/// full state each return the whole expected state. No snapshot or short key
/// is added, and the database's sequence shows no write at all.
#[tokio::test]
async fn departure_view_reads_the_state_after_it_without_writing() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (fork, _) = seed_fork(services).await?;
	let expected = fork.after_kick();
	let before = rows(services).await;
	let sequence = services.db.engine.current_sequence();
	let view = services
		.state_accessor
		.user_visible_state(fork.member, fork.room, None)
		.await?
		.expect("departed member may read state");

	assert_reads(services, &view, &expected).await?;

	let base = services
		.state_accessor
		.state_full_pdus(view.base())
		.map(Event::into_pdu);

	let applied = services
		.state_accessor
		.view_apply(view, base)
		.map(|pdu| entry(&pdu))
		.collect()
		.map(in_order)
		.await;

	assert_eq!(applied, expected, "the helper over the base's state");
	assert_eq!(rows(services).await, before, "a read added a row");
	assert_eq!(services.db.engine.current_sequence(), sequence, "a read wrote");

	Ok(())
}

/// A departure whose key was never interned is read under its logical key.
///
/// The member's join was never compressed into any state, so the kick's key
/// has no short ID and the kick's snapshot does not hold it. Every read still
/// returns the kick, and no short key is allocated. Once the key is interned
/// for an unrelated event, the base still lacks it, and the reads agree.
#[tokio::test]
async fn departure_without_a_key_mapping_reads_its_logical_cell() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!unmapped:localhost");
	let owner = user_id!("@owner:localhost");
	let member = user_id!("@member:localhost");
	let create = event_id!("$create:localhost");
	let join = event_id!("$join:localhost");
	let kick = event_id!("$kick:localhost");
	let shortroomid = services
		.short
		.get_or_create_shortroomid(room)
		.await?;

	let member_key = member.as_str();
	let create_content = json!({ "creator": owner, "room_version": "10" });
	let state_events = [
		(1, create, "m.room.create", "", create_content),
		(2, join, "m.room.member", member_key, json!({ "membership": "join" })),
		(3, kick, "m.room.member", member_key, json!({ "membership": "leave" })),
	];

	store_state(services, shortroomid, room, owner, &state_events);

	let created = compress_state(services, &StateEventType::RoomCreate, "", create).await;

	save_event_state(services, kick, room, Arc::new([created].into())).await?;

	let memberships = [
		(room, member, MembershipState::Join, 2),
		(room, member, MembershipState::Leave, 3),
	];

	set_memberships(services, owner, memberships).await?;

	let lookup_member_key = || {
		services
			.short
			.get_shortstatekey(&StateEventType::RoomMember, member_key)
	};

	assert!(lookup_member_key().await.is_not_found(), "the fixture interned the key");

	let expected = in_order(
		[
			("m.room.create".into(), String::new(), create.to_owned()),
			("m.room.member".into(), member_key.into(), kick.to_owned()),
		]
		.into(),
	);

	let view = services
		.state_accessor
		.user_visible_state(member, room, None)
		.await?
		.expect("departed member may read state");

	assert_reads(services, &view, &expected).await?;
	assert!(lookup_member_key().await.is_not_found(), "a read interned the key");

	compress_state(services, &StateEventType::RoomMember, member_key, join).await;

	let interned = services
		.state_accessor
		.user_visible_state(member, room, None)
		.await?
		.expect("departed member may read state");

	assert_ne!(interned, view, "the view captures the interned key");
	assert_reads(services, &interned, &expected).await
}

/// Only a departure with no event or no snapshot falls back to its position.
///
/// A leave recorded at a count with no event, as a state reset records one,
/// reads the snapshot of the message after it. A leave event stored without a
/// snapshot, with no event after it, reads the room's current state.
#[tokio::test]
async fn departure_falls_back_only_without_an_event_or_snapshot() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let reset = user_id!("@reset:localhost");
	let unrecorded = user_id!("@unrecorded:localhost");
	let after_reset = event_id!("$after-reset:localhost");
	let leave = event_id!("$unrecorded-leave:localhost");
	let Fork { room, create, .. } = Fork::new();
	let created = compress_state(services, &StateEventType::RoomCreate, "", create).await;
	let after_reset_state =
		save_event_state(services, after_reset, room, Arc::new([created].into())).await?;

	let (fork, snapshots) = seed_fork(services).await?;
	let shortroomid = services
		.short
		.get_or_create_shortroomid(fork.room)
		.await?;

	let content = json!({ "msgtype": "m.text", "body": "after the reset" });

	store_messages(services, fork.owner, &content, &[(shortroomid, fork.room, 8, after_reset)]);

	let content = json!({ "membership": "leave" });
	let state_events = [(9, leave, "m.room.member", unrecorded.as_str(), content)];

	store_state(services, shortroomid, fork.room, fork.owner, &state_events);

	let memberships = [
		(fork.room, reset, MembershipState::Join, 2),
		(fork.room, reset, MembershipState::Leave, 7),
		(fork.room, unrecorded, MembershipState::Join, 2),
		(fork.room, unrecorded, MembershipState::Leave, 9),
	];

	set_memberships(services, fork.owner, memberships).await?;

	let expected = [(reset, after_reset_state), (unrecorded, snapshots.current)];

	for (user, positional) in expected {
		let view = services
			.state_accessor
			.user_visible_state(user, fork.room, None)
			.await?;

		assert_eq!(view, Some(positional.into()), "{user} reads positionally");
	}

	Ok(())
}

/// A departure whose snapshot is not the room's returns an error.
///
/// The kicks name, in turn, a snapshot that was never stored, one without a
/// create event, and one whose create event belongs to another room. Each read
/// must return the error of its own cause, none of them `NotFound`, even though
/// the room has current state.
#[tokio::test]
async fn departure_base_outside_the_room_is_an_error() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!outside:localhost");
	let foreign = room_id!("!foreign:localhost");
	let owner = user_id!("@owner:localhost");
	let create = event_id!("$create:localhost");
	let foreign_create = event_id!("$foreign-create:localhost");
	let topic = event_id!("$topic:localhost");
	let departures = [
		(
			user_id!("@dangling:localhost"),
			event_id!("$dangling:localhost"),
			"Missing state IDs",
		),
		(
			user_id!("@uncreated:localhost"),
			event_id!("$uncreated:localhost"),
			"Not found in room state",
		),
		(
			user_id!("@foreign:localhost"),
			event_id!("$foreign:localhost"),
			"is not a state of",
		),
	];

	let shortroomid = services
		.short
		.get_or_create_shortroomid(room)
		.await?;

	let foreign_shortroomid = services
		.short
		.get_or_create_shortroomid(foreign)
		.await?;

	let create_content = json!({ "creator": owner, "room_version": "10" });
	let leave = json!({ "membership": "leave" });
	let member = |index: usize| departures[index].0.as_str();
	let state_events = [
		(1, create, "m.room.create", "", create_content.clone()),
		(2, departures[0].1, "m.room.member", member(0), leave.clone()),
		(3, departures[1].1, "m.room.member", member(1), leave.clone()),
		(4, departures[2].1, "m.room.member", member(2), leave),
	];

	store_state(services, shortroomid, room, owner, &state_events);

	let foreign_events = [(1, foreign_create, "m.room.create", "", create_content)];

	store_state(services, foreign_shortroomid, foreign, owner, &foreign_events);

	let topic_content = json!({ "topic": "before" });
	let pdu = with_state_key(pdu_json(topic, room, owner, "m.room.topic", &topic_content), "");

	outlier(services, topic, &pdu);

	let create_type = StateEventType::RoomCreate;
	let created = compress_state(services, &create_type, "", create).await;
	let foreign_created = compress_state(services, &create_type, "", foreign_create).await;
	let titled = compress_state(services, &StateEventType::RoomTopic, "", topic).await;
	let bases = [created, titled, foreign_created];

	for ((_, departure, _), base) in departures.iter().zip(bases) {
		save_event_state(services, departure, room, Arc::new([base].into())).await?;
	}

	let dangling = services
		.short
		.get_shorteventid(departures[0].1)
		.await?;

	services.db["shorteventid_shortstatehash"].aput::<8, 8, _, _>(dangling, u64::MAX);

	save_room_state(services, room, Arc::new([created, titled].into())).await?;

	for (count, (user, _, cause)) in (2..).zip(departures) {
		let memberships = [
			(room, user, MembershipState::Join, 1),
			(room, user, MembershipState::Leave, count),
		];

		set_memberships(services, owner, memberships).await?;

		let read = services
			.state_accessor
			.user_visible_state(user, room, None)
			.await;

		let refused = read
			.as_ref()
			.is_err_and(|error| !error.is_not_found() && error.to_string().contains(cause));

		assert!(refused, "{user} read {read:?}, not {cause:?}");
	}

	Ok(())
}

/// A strict read skips the entry a departure replaces, before reading it.
///
/// With the join the kick replaces made unreadable, the strict read still
/// returns the state after the kick; with a surviving entry unreadable, it
/// fails.
#[tokio::test]
async fn strict_read_skips_only_the_replaced_entry() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (fork, _) = seed_fork(services).await?;
	let view = services
		.state_accessor
		.user_visible_state(fork.member, fork.room, None)
		.await?
		.expect("departed member may read state");

	let strict = || {
		services
			.state_accessor
			.view_full_pdus_strict(view.clone())
			.map_ok(|pdu| entry(&pdu))
			.try_collect()
			.map_ok(in_order)
	};

	services.db["eventid_pduid"].remove(fork.join);

	assert_eq!(strict().await?, fork.after_kick(), "the replaced join was read");

	services.db["eventid_pduid"].remove(fork.topic);

	assert!(strict().await.is_err(), "a surviving entry's failure was lost");

	Ok(())
}

/// A read-only database reads a departure's state as a writable one does.
///
/// The first phase stores the fork and syncs it; the second reopens the
/// database read-only, where storing the derived state was never possible.
#[tokio::test]
async fn read_only_store_reads_the_state_after_a_departure() -> Result {
	let read_only = Figment::new()
		.merge(("rocksdb.read_only", true))
		.merge(("database_migrations", false));

	let config = |phase| if phase == 0 { Figment::new() } else { read_only };
	let Some((phase, fixture)) = phased_fixture(2, config).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	if phase == 0 {
		seed_fork(services).await?;

		return services.db.engine.sync();
	}

	assert!(services.db.is_read_only(), "the second phase must open read-only");

	let fork = Fork::new();
	let view = services
		.state_accessor
		.user_visible_state(fork.member, fork.room, None)
		.await?
		.expect("departed member may read state");

	assert_reads(services, &view, &fork.after_kick()).await
}

#[implement(Fork)]
fn new() -> Self {
	Self {
		room: room_id!("!fork:localhost"),
		owner: user_id!("@owner:localhost"),
		member: user_id!("@member:localhost"),
		create: event_id!("$create:localhost"),
		topic: event_id!("$topic:localhost"),
		join: event_id!("$join:localhost"),
		kick: event_id!("$kick:localhost"),
	}
}

/// The state after the kick, from the fixture's own events.
#[implement(Fork)]
fn after_kick(&self) -> Entries {
	let entries = [
		("m.room.create".into(), String::new(), self.create.to_owned()),
		("m.room.topic".into(), String::new(), self.topic.to_owned()),
		("m.room.member".into(), self.member.as_str().into(), self.kick.to_owned()),
	];

	in_order(entries.into())
}

fn in_order(entries: Entries) -> Entries { entries.into_iter().sorted().collect() }

/// Stores the fork and returns its ids with the snapshots a departure must not
/// read.
///
/// The kick's own snapshot holds the join and the earlier topic, the next
/// message's the join and a later topic.
async fn seed_fork(services: &Services) -> Result<(Fork, Snapshots)> {
	let ids = Fork::new();
	let next = event_id!("$next:localhost");
	let name = event_id!("$name:localhost");
	let retopic = event_id!("$retopic:localhost");
	let shortroomid = services
		.short
		.get_or_create_shortroomid(ids.room)
		.await?;

	let member_key = ids.member.as_str();
	let create_content = json!({ "creator": ids.owner, "room_version": "10" });
	let state_events = [
		(1, ids.create, "m.room.create", "", create_content),
		(2, ids.topic, "m.room.topic", "", json!({ "topic": "before" })),
		(3, ids.join, "m.room.member", member_key, json!({ "membership": "join" })),
		(4, ids.kick, "m.room.member", member_key, json!({ "membership": "leave" })),
		(6, name, "m.room.name", "", json!({ "name": "after" })),
	];

	store_state(services, shortroomid, ids.room, ids.owner, &state_events);

	let content = json!({ "msgtype": "m.text", "body": "later" });

	store_messages(services, ids.owner, &content, &[(shortroomid, ids.room, 5, next)]);

	let content = json!({ "topic": "after" });
	let pdu =
		with_state_key(pdu_json(retopic, ids.room, ids.owner, "m.room.topic", &content), "");

	outlier(services, retopic, &pdu);

	let topic_type = StateEventType::RoomTopic;
	let member_type = StateEventType::RoomMember;
	let created = compress_state(services, &StateEventType::RoomCreate, "", ids.create).await;
	let topic_before = compress_state(services, &topic_type, "", ids.topic).await;
	let topic_after = compress_state(services, &topic_type, "", retopic).await;
	let joined = compress_state(services, &member_type, member_key, ids.join).await;
	let kicked = compress_state(services, &member_type, member_key, ids.kick).await;
	let named = compress_state(services, &StateEventType::RoomName, "", name).await;

	let before_kick = Arc::new([created, topic_before, joined].into());
	let before_next = Arc::new([created, topic_after, joined].into());

	save_event_state(services, ids.kick, ids.room, before_kick).await?;

	let positional = save_event_state(services, next, ids.room, before_next).await?;
	let state = Arc::new([created, topic_before, kicked, named].into());
	let current = save_room_state(services, ids.room, state).await?;
	let memberships = [
		(ids.room, ids.member, MembershipState::Join, 3),
		(ids.room, ids.member, MembershipState::Leave, 4),
	];

	set_memberships(services, ids.owner, memberships).await?;

	Ok((ids, Snapshots { current, positional }))
}

/// Checks every read of a view against the expected state.
///
/// The point reads cover every expected key and one the state lacks; the full
/// reads are compared whole, keys included.
async fn assert_reads(services: &Services, view: &StateView, expected: &Entries) -> Result {
	let accessor = &services.state_accessor;

	for (kind, state_key, event_id) in expected {
		let pdu = accessor
			.view_get(view, &kind.as_str().into(), state_key)
			.await?;

		assert_eq!(pdu.event_id(), &**event_id, "point read of {kind} {state_key:?}");
	}

	let absent = accessor
		.view_get(view, &StateEventType::RoomName, "")
		.await;

	assert!(absent.is_not_found(), "point read of an absent key: {absent:?}");

	let pdus = accessor
		.view_full_pdus(view.clone())
		.map(|pdu| entry(&pdu))
		.collect()
		.map(in_order)
		.await;

	let full = accessor
		.view_full(view.clone())
		.map(|((kind, state_key), pdu)| (kind.to_string(), state_key.to_string(), event_id(&pdu)))
		.collect()
		.map(in_order)
		.await;

	let strict = accessor
		.view_full_pdus_strict(view.clone())
		.map_ok(|pdu| entry(&pdu))
		.try_collect()
		.map_ok(in_order)
		.await?;

	let keyed = accessor
		.view_full_keyed_ids(view.clone())
		.map(|((kind, state_key), event_id)| (kind.to_string(), state_key.to_string(), event_id))
		.collect()
		.map(in_order)
		.await;

	assert_eq!(&pdus, expected, "full PDUs");
	assert_eq!(&full, expected, "full map");
	assert_eq!(&strict, expected, "strict full PDUs");
	assert_eq!(&keyed, expected, "full keyed IDs");

	Ok(())
}

fn entry<E: Event>(pdu: &E) -> Entry {
	let state_key = pdu.state_key().unwrap_or_default().to_owned();

	(pdu.kind().to_string(), state_key, event_id(pdu))
}

fn event_id<E: Event>(pdu: &E) -> OwnedEventId { pdu.event_id().to_owned() }

/// Counts the rows of every map a writing read would grow.
///
/// Comparing the counts before and after the reads detects any inserted row.
async fn rows(services: &Services) -> Vec<usize> {
	join_all(
		WRITTEN
			.iter()
			.map(|map| services.db[*map].raw_keys().count()),
	)
	.await
}
