use futures::{FutureExt, TryFutureExt};
use ruma::{
	EventId, OwnedEventId, OwnedRoomId, event_id, events::StateEventType, owned_room_id, room_id,
};
use serde::Deserialize;
use serde_json::json;
use tuwunel_core::Result;
use tuwunel_database::{Cbor, deserialize_from_slice};
use tuwunel_matrix::StateKey;

use super::{
	Entries, advance, blob, connection, digest, event, event_row, memo, pointer, shortroomid,
	snapshot, state_key,
};
use crate::{
	Services,
	migrations::manifold::tests::config,
	rooms::{state_compressor::parse_compressed_state_event, timeline::Mapped},
	sync::Connection,
	test_utils::{fixture, text},
};

// A layer, its parent and the full state it leaves.
type Layer = (u64, Option<u64>, Entries);

// `Some(room)` as the stored copy names it, `Some(None)` for a copy naming no
// room, `None` for a damaged timeline mapping.
type Found = Option<Option<OwnedRoomId>>;

#[derive(Deserialize)]
struct Located {
	room_id: Option<OwnedRoomId>,
}

#[tokio::test]
async fn blobs_read_back_through_the_compressor() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;
	let cells = [
		(1, "m.room.create", ""),
		(2, "m.room.name", ""),
		(3, "m.room.topic", ""),
		(4, "m.room.member", "@a:x"),
	];

	for (short, kind, key) in cells {
		state_key(db, short, kind, key);
	}

	let history: [Layer; 7] = [
		(10, None, [(1, 101), (2, 102), (3, 103)].into()),
		(11, Some(10), [(1, 101), (2, 112)].into()),
		(12, Some(11), [(1, 101), (2, 112), (3, 123)].into()),
		(13, Some(12), [(1, 101), (2, 112), (3, 123), (4, 134)].into()),
		(14, Some(13), [(1, 141), (2, 112), (3, 123), (4, 134)].into()),
		(15, Some(14), [(1, 141), (2, 112), (4, 134)].into()),
		(16, Some(15), [(1, 141), (2, 162), (4, 134)].into()),
	];

	for (handle, parent, state) in &history {
		let parent = parent.map(|parent| (parent, state_of(&history, parent)));

		snapshot(db, *handle, parent, state);
	}

	for (handle, _, state) in &history {
		assert_eq!(
			loaded(services, *handle).await,
			Ok(state.clone()),
			"snapshot {handle} reads back through the compressor as written",
		);
	}

	Ok(())
}

#[tokio::test]
async fn blob_bytes_follow_the_compressor_layout() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let db = &fixture.services.db;

	blob(db, 20, None, &[(1, 2)].into(), &Entries::new());
	blob(db, 21, Some(20), &[(3, 4)].into(), &[(1, 2)].into());
	blob(db, 22, Some(20), &[(5, 6)].into(), &Entries::new());

	let cases = [
		(20, [0, 1, 2].as_slice(), "a root holds its parent of 0 and its entries"),
		(21, &[20, 3, 4, 0, 1, 2], "a layer's removals follow one separator"),
		(22, &[20, 5, 6], "a layer removing nothing holds no separator"),
	];

	for (handle, words, case) in cases {
		let stored = db["shortstatehash_statediff"]
			.get(&u64::to_be_bytes(handle))
			.map_ok(|value| value.to_vec())
			.await;

		let expected: Vec<u8> = words
			.iter()
			.flat_map(|word: &u64| word.to_be_bytes())
			.collect();

		assert_eq!(text(stored), Ok(expected), "{case}");
	}

	Ok(())
}

#[tokio::test]
async fn dictionaries_read_both_ways() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let cells = [(1, StateEventType::RoomCreate, ""), (2, StateEventType::RoomMember, "@a:x")];

	for (short, kind, key) in &cells {
		state_key(&services.db, *short, &kind.to_cow_str(), key);
	}

	for (short, kind, key) in cells {
		let forward = services.short.get_shortstatekey(&kind, key).await;
		let reverse = services
			.short
			.get_statekey_from_short(short)
			.await;

		assert_eq!(
			text(forward),
			Ok(short),
			"the forward dictionary names {kind} {key:?} by its short key",
		);

		assert_eq!(
			text(reverse),
			Ok((kind, StateKey::from(key))),
			"the reverse dictionary names short key {short} by its cell",
		);
	}

	Ok(())
}

#[tokio::test]
async fn references_land_where_their_readers_look() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;
	let room_id = room_id!("!r:x");

	pointer(db, room_id, 30);
	event_row(db, 7, 31);
	memo(db, event_id!("$m7:x"), 32);
	digest(db, b"digest", 33);
	connection(db, b"conn", [(room_id, 34)])?;
	shortroomid(db, room_id, 35);

	let pointed = services
		.state
		.get_room_shortstatehash(room_id)
		.await;

	assert_eq!(text(pointed), Ok(30), "the room's pointer names its snapshot");

	let raw = [
		("shorteventid_shortstatehash", &7_u64.to_be_bytes()[..], 31_u64, "an event row"),
		("eventid_resolvedstate", b"$m7:x", 32, "a memo"),
		("statehash_shortstatehash", b"digest", 33, "a digest"),
	];

	for (column, key, handle, case) in raw {
		let stored = db[column]
			.get(key)
			.map_ok(|value| value.to_vec())
			.await;

		assert_eq!(
			text(stored),
			Ok(handle.to_be_bytes().to_vec()),
			"{case} holds its snapshot as 8 bytes",
		);
	}

	let held = db["userdeviceconnid_conn"]
		.get(b"conn")
		.map(|stored| stored.and_then(|value| deserialize_from_slice(&value)))
		.map_ok(|Cbor(connection): Cbor<Connection>| {
			connection
				.rooms
				.get(room_id)
				.map(|room| room.shortstatehash)
		})
		.await;

	assert_eq!(text(held), Ok(Some(34)), "the connection holds the room at its snapshot");

	let short = services.short.get_shortroomid(room_id).await;

	assert_eq!(text(short), Ok(35), "the room's short id reads back");

	Ok(())
}

#[tokio::test]
async fn events_land_where_their_readers_look() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;
	let room_id = owned_room_id!("!r:x");
	let message = event_id!("$t:x");
	let outlier = event_id!("$o:x");
	let create = event_id!("$c:x");
	let event_json = |event_id: &EventId| json!({"event_id": event_id, "room_id": room_id, "type": "m.room.message"});

	shortroomid(db, &room_id, 40);
	event(db, 41, message, &event_json(message), Some((40, 1)));
	event(db, 42, outlier, &event_json(outlier), None);
	event(
		db,
		43,
		create,
		&json!({"event_id": create, "type": "m.room.create", "state_key": ""}),
		Some((40, 2)),
	);

	let cases = [
		(message, Some(room_id.clone()), "a timeline event"),
		(outlier, Some(room_id.clone()), "an outlier"),
		(create, None, "a timeline create stored without its room"),
	];

	for (event_id, expected, case) in cases {
		assert_eq!(
			room_of(services, event_id).await,
			Ok(Some(expected)),
			"{case} reads back through the checked reader with its room",
		);
	}

	let short = services.short.get_shorteventid(message).await;
	let event_id: Result<OwnedEventId> = services.short.get_eventid_from_short(41).await;

	assert_eq!(text(short), Ok(41), "an event id names its short id");
	assert_eq!(text(event_id), Ok(message.to_owned()), "a short id names its event id");

	Ok(())
}

#[tokio::test]
async fn the_counter_passes_what_was_seeded() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let past = services
		.globals
		.current_count()
		.saturating_add(50);

	advance(services, past);

	let next = *services.globals.next_count();

	assert!(next > past, "the next count {next} passes the seeded {past}");

	Ok(())
}

fn state_of(history: &[Layer], handle: u64) -> &Entries {
	history
		.iter()
		.find_map(|(other, _, state)| other.eq(&handle).then_some(state))
		.expect("every parent precedes its child in the history")
}

async fn loaded(services: &Services, handle: u64) -> Result<Entries, String> {
	let state = services
		.state_compressor
		.load_shortstatehash_info(handle)
		.map_ok(|frames| {
			frames
				.last()
				.into_iter()
				.flat_map(|frame| frame.full_state.iter().copied())
				.map(parse_compressed_state_event)
				.collect()
		})
		.await;

	text(state)
}

async fn room_of(services: &Services, event_id: &EventId) -> Result<Found, String> {
	let found = services
		.timeline
		.get_checked(event_id)
		.map_ok(|mapped| match mapped {
			| Mapped::Damaged => None,
			| Mapped::Event(Located { room_id }) => Some(room_id),
		})
		.await;

	text(found)
}
