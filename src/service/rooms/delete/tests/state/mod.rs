//! A purge deletes a room's state in one write: its pointer, its stored version
//! and every manifold row.
//!
//! The rows are found by a scan. When it fails, the pointer and the stored version
//! are deleted without them, and every row stays but one: the version row that
//! would still name the room's current state.

use ruma::{OwnedEventId, RoomId, RoomVersionId, UserId, room_id};
use serde_json::{Value, json};
use tuwunel_core::{Error, Result, config::Figment, result::NotFound};
use tuwunel_database::{Interfix, keyval::KeyBuf, serialize_key};

use super::{VERSION, purge};
use crate::{
	Services,
	integrity::manifold::walk,
	rooms::manifold::tests::{
		oracle::cell,
		writer::{commit_cell, current_rows_of},
	},
	test_utils::{
		Crash, ExpectedRow, alice, bob, crash_at_write, expected_at_write, fixture, full_state,
		manifold_rows, member_event, phased_fixture, public_room, receive, signed, state_pointer,
		timeline_room, versions, with_field,
	},
};

const POINTER: &str = "roomid_shortstatehash";
const META: &str = "shortstatehash_statemeta";
const CURRENT: &str = "roomcell_shorteventid";
const MAIN: &str = "roomcellposition_shorteventid";

/// A purged room keeps no manifold row and no pointer.
///
/// A neighbour whose ID extends the room's keeps all of its own.
#[tokio::test]
async fn a_purged_room_keeps_no_manifold_row() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, neighbour) = (room_id!("!purge:x"), room_id!("!purge:x.y"));
	let held = branched_room(services, room).await?;
	let kept = branched_room(services, neighbour).await?;
	let pointer = state_pointer(services, neighbour);

	purge(services, room).await?;

	let left: Vec<_> = held
		.iter()
		.filter(|(map, key, _)| services.db[*map].exists_blocking(key).is_ok())
		.collect();

	assert!(left.is_empty(), "the purge left {left:?}");
	assert_eq!(manifold_rows(services, room).await?, [], "the purge left the room rows");
	assert!(services.db[POINTER].get(room).await.is_missing(), "the purge left the pointer");
	assert_eq!(manifold_rows(services, neighbour).await?, kept, "a neighbour's rows changed");
	assert_eq!(state_pointer(services, neighbour), pointer, "a neighbour's pointer changed");

	Ok(())
}

/// A purge deletes the room's pointer, its stored version and its manifold rows
/// together.
///
/// Each row's own notification finds every other gone.
#[tokio::test]
async fn a_purge_deletes_the_rows_with_the_pointer() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!purge:x");
	let held = branched_room(services, room).await?;

	services.db[VERSION].insert(room, b"11");

	let rows: Vec<_> = held
		.into_iter()
		.map(|(map, key, _)| (map, key))
		.chain([POINTER, VERSION].map(|map| (map, KeyBuf::from_slice(room.as_bytes()))))
		.map(|(map, key)| (map, key, None))
		.collect();

	let lock = services.state.mutex.lock(room).await;
	let purge = services
		.state
		.delete_room_shortstatehash(room, &lock);

	let seen = expected_at_write(services, &rows, purge).await?;

	assert_eq!(seen, vec![Some(true); rows.len()], "a row deleted apart from the others");

	Ok(())
}

/// A manifold key that does not decode fails the purge's scan, and the pointer
/// and the stored version go all the same.
///
/// The purge reports the scan's error. The room's manifold rows stay, but its
/// current state no longer names a version, which the integrity check does not
/// report in a room without a pointer. Once the key is gone, the room's next first
/// write clears what the purge left.
#[tokio::test]
async fn a_failed_scan_still_deletes_the_pointer() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!purge:x");
	let cut_position: [&[u8]; 3] = [room.as_bytes(), b"\xFFt\xFFa\xFF", &[1, 2, 3]];

	branched_room(services, room).await?;
	services.db[VERSION].insert(room, b"11");
	services.db[MAIN].insert(&cut_position.concat(), b"");

	let version = serialize_key((room, Interfix))?;
	let (unset, held): (Vec<_>, Vec<_>) = manifold_rows(services, room)
		.await?
		.into_iter()
		.partition(|(map, key, _)| *map == CURRENT && *key == version);

	let lock = services.state.mutex.lock(room).await;
	let purge = services
		.state
		.delete_room_shortstatehash(room, &lock)
		.await;

	assert!(matches!(purge, Err(Error::SerdeDe(..))), "the scan's error: {purge:?}");
	assert!(services.db[POINTER].get(room).await.is_missing(), "the purge left the pointer");
	assert!(services.db[VERSION].get(room).await.is_missing(), "the purge left the version");
	assert_eq!(unset.len(), 1, "the room's current state names a version");
	assert_eq!(
		manifold_rows(services, room).await?,
		held,
		"the failed scan deletes the version row alone"
	);

	let found = walk(services, 8).await?.counts;

	assert!(
		!found.contains_key("current-not-pointer"),
		"no pointer is there to differ: {found:?}"
	);

	drop(lock);
	services.db[MAIN].remove(&cut_position.concat());

	let first = commit_cell(services, room, "t", "a", 5).await?;

	assert_eq!(
		current_rows_of(services, room).await?,
		(Some(first), vec![(cell("t", "a"), 5)]),
		"the next first write leaves its own state alone"
	);

	assert_eq!(versions(services, room).await?, [first], "and no version but its own");

	Ok(())
}

/// A crash at the purge's write leaves the room's state whole or wholly gone.
///
/// The first purge is lost with the crash: the room's state still reads whole, and
/// the room has as many rows in each map as a twin that was never purged. The same
/// purge run again is durable, and nothing of the room's state is left.
#[tokio::test]
async fn a_crash_in_the_purge_leaves_all_or_none() -> Result {
	let Some((phase, fixture)) = phased_fixture(3, |_| Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (twin, crashed) = (room_id!("!twin:x"), room_id!("!crashed:x"));

	match phase {
		| 0 => {
			branched_room(services, twin).await?;
			branched_room(services, crashed).await?;
			crash_purging(services, crashed, Crash::Before).await
		},
		| 1 => {
			let pointer = state_pointer(services, crashed).expect("the pointer survives");
			let state = full_state(services, pointer).await?;
			let rows = manifold_rows(services, crashed).await?;
			let expected = manifold_rows(services, twin).await?;

			assert_eq!(state.len(), 5, "the room's state after the lost purge");
			assert_eq!(maps(&rows), maps(&expected), "the lost purge took rows");

			crash_purging(services, crashed, Crash::After).await
		},
		| _ => {
			let pointer = services.db[POINTER].get(crashed).await;
			let rows = manifold_rows(services, crashed).await?;

			assert!(rows.is_empty(), "the durable purge left {rows:?}");
			assert!(pointer.is_missing(), "the durable purge left the pointer");
			assert!(state_pointer(services, twin).is_some(), "the twin lost its pointer");

			Ok(())
		},
	}
}

/// The integrity check accepts the state row a soft-failed event keeps when its
/// room is purged.
///
/// The event is an outlier, which the purge's walk of the timeline never meets.
/// Placing its successor recorded the state after the soft-failed event, so its
/// row names two states, and the purge deletes both.
#[tokio::test]
async fn a_purged_rooms_soft_failed_event_is_no_fault() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!purge:x");
	let (member, creator) = (alice(), bob());
	let [create, join, rules] = public_room(services, room)?;
	let joined = member_event(room, member, "join", &create.0, &rules.0);
	let joined = signed(services, &RoomVersionId::V11, joined)?;
	let event = |sender: &UserId, prev: &OwnedEventId, auth: &[&OwnedEventId], fields: Value| {
		let event = json!({
			"room_id": room,
			"sender": sender,
			"origin_server_ts": 2,
			"depth": 5,
			"prev_events": [prev],
			"auth_events": auth,
		});

		let fields = fields.as_object().cloned().unwrap_or_default();
		let event = fields
			.into_iter()
			.fold(event, |event, (name, value)| with_field(event, &name, value));

		signed(services, &RoomVersionId::V11, event)
	};

	let membership = |content: Value| json!({ "type": "m.room.member", "state_key": member, "content": content });
	let banned = membership(json!({ "membership": "ban" }));
	let renamed = membership(json!({ "membership": "join", "displayname": "late" }));
	let message = json!({ "type": "m.room.message", "content": { "body": "over it" } });

	let ban = event(creator, &joined.0, &[&create.0, &join.0, &joined.0], banned)?;
	let late = event(member, &joined.0, &[&create.0, &rules.0, &joined.0], renamed)?;
	let over = event(creator, &late.0, &[&create.0, &join.0], message)?;
	let late_id = late.0.clone();
	let origin = services.globals.server_name();

	timeline_room(services, room, [create, join, rules, joined, ban]).await?;

	let refused = receive(services, origin, room, late).await?;
	let placed = receive(services, origin, room, over).await?;
	let short = services.short.get_shorteventid(&late_id).await?;
	let recorded = services.state.get_event_state(short).await?;

	assert!(refused.is_none(), "a banned member's new name is soft-failed");
	assert!(placed.is_some(), "the event over it is placed");
	assert!(recorded.after.is_some(), "which records the state after it");
	assert_eq!(walk(services, 8).await?.counts, [].into(), "a live room holds no fault");

	purge(services, room).await?;

	let left = services.state.get_event_state(short).await?;
	let version = services.manifold.resolve(left.before).await?;

	assert!(left.after.is_some(), "the purge leaves the event's row");
	assert!(version.is_none(), "whose states it deleted");
	assert_eq!(walk(services, 8).await?.counts, [].into(), "and that is no fault");

	Ok(())
}

/// Ends the process at the write of the purge's state step.
///
/// The cork holds the write in the WAL's buffer, so the purge is durable only once
/// a flush follows it, as in a crash after the write.
async fn crash_purging(services: &Services, room: &RoomId, crash: Crash) -> Result {
	let lock = services.state.mutex.lock(room).await;
	let pointer = state_pointer(services, room).expect("the room has state");
	let rows = [
		(POINTER, KeyBuf::from_slice(room.as_bytes())),
		(META, KeyBuf::from_slice(&pointer.to_be_bytes())),
	];

	let _cork = services.db.cork();
	let purge = services
		.state
		.delete_room_shortstatehash(room, &lock);

	crash_at_write(services, &rows, crash, purge).await
}

fn maps(rows: &[ExpectedRow]) -> Vec<&'static str> { rows.iter().map(|(map, ..)| *map).collect() }

/// Follows a room whose state branched, and lists its manifold rows.
///
/// Three names follow one another from the join rules, beside the room's topic.
/// The state before the second name opens a group and the state before the third
/// continues it, so the group has a tail row. Each name is dated after the last,
/// so the newest stands and every such room has as many rows.
async fn branched_room(services: &Services, room: &RoomId) -> Result<Vec<ExpectedRow>> {
	let [create, join, rules] = public_room(services, room)?;
	let after = |prev: &OwnedEventId, ts: u64, kind: &str, content: Value| {
		let event = json!({
			"type": kind,
			"state_key": "",
			"content": content,
			"room_id": room,
			"sender": bob(),
			"origin_server_ts": ts,
			"depth": 4,
			"prev_events": [prev],
			"auth_events": [create.0, join.0],
		});

		signed(services, &RoomVersionId::V11, event)
	};

	let topic = after(&rules.0, 2, "m.room.topic", json!({ "topic": "beside" }))?;
	let first = after(&rules.0, 3, "m.room.name", json!({ "name": "first" }))?;
	let second = after(&first.0, 4, "m.room.name", json!({ "name": "second" }))?;
	let third = after(&second.0, 5, "m.room.name", json!({ "name": "third" }))?;

	timeline_room(services, room, [create, join, rules, topic]).await?;

	for name in [first, second, third] {
		let placed = receive(services, services.globals.server_name(), room, name).await?;

		assert!(placed.is_some(), "a name of {room} is not accepted");
	}

	let rows = manifold_rows(services, room).await?;
	let count = |map: &str, len: usize| {
		rows.iter()
			.filter(|(name, key, _)| *name == map && key.len() >= len)
			.count()
	};

	let side = count("roomgroupcellposition_shorteventid", 0);
	let tails = count(META, 9);

	assert_eq!((side, tails), (2, 1), "{room} has no group of two versions");

	Ok(rows)
}
