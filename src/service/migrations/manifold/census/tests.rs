use futures::TryFutureExt;
use ruma::{OwnedEventId, OwnedRoomId, RoomId, owned_room_id};
use serde_json::json;
use tuwunel_core::{Result, err};
use tuwunel_database::Database;

use super::{Census, Room, census};
use crate::{
	Services,
	migrations::{
		conduit::migrate_pdus,
		manifold::{
			legacy::{
				Legacy,
				encode::{
					Entries, blob, connection, event, event_row, memo, pointer, shortroomid,
					snapshot, state_key,
				},
			},
			tests::config,
		},
	},
	rooms::state::event_row::State as EventState,
	test_utils::{fixture, text},
};

const CREATE: u64 = 1;
const TOPIC: u64 = 2;

const POINTERS: &str = "roomid_shortstatehash";
const EVENT_ROWS: &str = "shorteventid_shortstatehash";
const MEMOS: &str = "eventid_resolvedstate";
const CONNECTIONS: &str = "userdeviceconnid_conn";
const STATEDIFF: &str = "shortstatehash_statediff";
const STATEKEY: &str = "statekey_shortstatekey";

// A room with its handles and its pointer.
type FiledRoom = (OwnedRoomId, Vec<u64>, Option<u64>);

#[derive(Debug, Eq, PartialEq)]
struct Filed {
	rooms: Vec<FiledRoom>,
	unplaced: u64,
	damaged: u64,
	ceiling: u64,
}

#[tokio::test]
async fn every_reference_source_holds_its_snapshot() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;
	let room_id = owned_room_id!("!a:x");
	let both = EventState { before: 13, after: Some(14) }.encode();

	intern(db);
	rooted(db, &room_id, 1001, 10);

	for handle in 11..=17 {
		child(db, handle, handle.saturating_sub(1));
	}

	pointer(db, &room_id, 11);
	event_row(db, 2001, 12);
	db[EVENT_ROWS].insert(&2002_u64.to_be_bytes(), both);
	memo(db, &event_id(3001), 15);
	connection(db, b"c1", [(&*room_id, 16)])?;
	connection(db, b"c2", [(&*room_id, 0)])?;

	let legacy = Legacy::open(services).await?;
	let rooms = vec![(room_id, (11..=16).collect(), Some(11))];

	let expected = Filed {
		rooms: rooms.clone(),
		unplaced: 0,
		damaged: 0,
		ceiling: 16,
	};

	let actual = taken(services, &legacy).await;

	assert_eq!(
		actual,
		Ok(expected),
		"every reference source holds its snapshots, and a handle of 0 none",
	);

	// Each case adds one damaged row; the rooms change only for a zero pointer.
	let zero_room = owned_room_id!("!z:x");
	let with_zero = vec![rooms[0].clone(), (zero_room.clone(), vec![], Some(0))];
	let filed = |rooms: &[FiledRoom], damaged| Filed {
		rooms: rooms.to_vec(),
		unplaced: 0,
		damaged,
		ceiling: 16,
	};

	event_row(db, 2004, 0);

	let actual = taken(services, &legacy).await;

	assert_eq!(actual, Ok(filed(&rooms, 1)), "an event row naming handle 0 is counted");

	memo(db, &event_id(3003), 0);

	let actual = taken(services, &legacy).await;

	assert_eq!(actual, Ok(filed(&rooms, 2)), "a memo naming handle 0 is counted");

	pointer(db, &zero_room, 0);

	let actual = taken(services, &legacy).await;

	assert_eq!(
		actual,
		Ok(filed(&with_zero, 3)),
		"a pointer of 0 stays on its room and is counted",
	);

	db[POINTERS].insert(b"not a room", 11_u64.to_be_bytes());

	let actual = taken(services, &legacy).await;

	assert_eq!(actual, Ok(filed(&with_zero, 4)), "a pointer keyed by no room id is counted");

	let long: Vec<u8> = 11_u64
		.to_be_bytes()
		.into_iter()
		.chain([0])
		.collect();

	db[POINTERS].insert(b"!w:x", long);

	let actual = taken(services, &legacy).await;

	assert_eq!(
		actual,
		Ok(filed(&with_zero, 5)),
		"a pointer value that is not 8 bytes is counted",
	);

	db[EVENT_ROWS].insert(&2003_u64.to_be_bytes(), [0; 5]);
	db[MEMOS].insert(event_id(3002).as_bytes(), [0; 3]);
	db[CONNECTIONS].insert(b"c3", b"\xFF");

	let actual = taken(services, &legacy).await;

	assert_eq!(
		actual,
		Ok(filed(&with_zero, 8)),
		"each reference row that does not decode is counted",
	);

	Ok(())
}

#[tokio::test]
async fn snapshots_place_in_the_room_their_root_names() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;
	let (a, b) = (owned_room_id!("!a:x"), owned_room_id!("!b:x"));

	intern(db);
	rooted(db, &a, 1001, 20);
	child(db, 21, 20);
	rooted(db, &b, 1002, 30);
	child(db, 40, 49);
	db[STATEDIFF].insert(&41_u64.to_be_bytes(), [0, 0, 0, 1]);
	child(db, 42, 43);
	child(db, 43, 42);
	snapshot(db, 44, None, &[(TOPIC, 1440)].into());
	snapshot(db, 45, None, &[(CREATE, 1445)].into());

	for handle in [21_u64, 30, 40, 41, 42, 44, 45] {
		event_row(db, handle.saturating_add(2000), handle);
	}

	let legacy = Legacy::open(services).await?;
	let rooms = vec![(a, vec![21], None), (b, vec![30], None)];

	let expected = Filed {
		rooms,
		unplaced: 5,
		damaged: 0,
		ceiling: 30,
	};

	let actual = taken(services, &legacy).await;

	assert_eq!(
		actual,
		Ok(expected),
		"a child places in its root's room; a missing parent, a malformed layer, a cycle, a \
		 root without its create and a create not stored place nowhere"
	);

	db[STATEKEY].put_raw(("m.room.create", ""), [0, 0, 0, 1]);

	let refused =
		err!(Database("The legacy state key of the room create event does not decode."));

	let actual = taken(services, &legacy).await;

	assert_eq!(
		actual,
		Err(refused.to_string()),
		"a create state key that does not decode refuses the census",
	);

	Ok(())
}

#[tokio::test]
async fn a_pointer_into_another_room_keeps_its_room() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;
	let (pointer_room, snapshot_room) = (owned_room_id!("!a:x"), owned_room_id!("!b:x"));

	intern(db);
	rooted(db, &pointer_room, 1001, 20);
	rooted(db, &snapshot_room, 1002, 30);
	child(db, 31, 30);
	pointer(db, &pointer_room, 31);

	let legacy = Legacy::open(services).await?;
	let rooms = vec![(pointer_room, vec![], Some(31)), (snapshot_room, vec![31], None)];

	let expected = Filed {
		rooms,
		unplaced: 0,
		damaged: 0,
		ceiling: 31,
	};

	let actual = taken(services, &legacy).await;

	assert_eq!(
		actual,
		Ok(expected),
		"a pointer keeps its own room while its snapshot places in another",
	);

	Ok(())
}

#[tokio::test]
async fn a_conduit_create_places_once_its_room_is_written() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;
	let room_id = owned_room_id!("!r:x");
	let create = event_id(1001);
	let pdu = json!({
		"event_id": create,
		"type": "m.room.create",
		"state_key": "",
		"content": {"room_version": "12"},
	});

	intern(db);
	shortroomid(db, &room_id, 500);
	event(db, 1001, &create, &pdu, Some((500, 1)));
	snapshot(db, 20, None, &[(CREATE, 1001)].into());
	child(db, 21, 20);
	event_row(db, 2020, 20);
	event_row(db, 2021, 21);

	let legacy = Legacy::open(services).await?;

	let expected = Filed {
		rooms: vec![],
		unplaced: 2,
		damaged: 0,
		ceiling: 0,
	};

	let actual = taken(services, &legacy).await;

	assert_eq!(actual, Ok(expected), "a create stored without its room places nothing");

	migrate_pdus(services).await?;
	let expected = Filed {
		rooms: vec![(room_id, vec![20, 21], None)],
		unplaced: 0,
		damaged: 0,
		ceiling: 21,
	};

	let actual = taken(services, &legacy).await;

	assert_eq!(
		actual,
		Ok(expected),
		"once its room is written into the create, its snapshots place there",
	);

	Ok(())
}

fn intern(db: &Database) {
	state_key(db, CREATE, "m.room.create", "");
	state_key(db, TOPIC, "m.room.topic", "");
}

// Stores a room's create event as an outlier and a root snapshot holding it.
fn rooted(db: &Database, room_id: &RoomId, shorteventid: u64, root: u64) {
	let create = event_id(shorteventid);
	let pdu = json!({
		"event_id": create,
		"room_id": room_id,
		"type": "m.room.create",
		"state_key": "",
	});

	event(db, shorteventid, &create, &pdu, None);
	snapshot(db, root, None, &[(CREATE, shorteventid)].into());
}

// A layer over `parent` changing the topic, never restating the create.
fn child(db: &Database, handle: u64, parent: u64) {
	blob(
		db,
		handle,
		Some(parent),
		&[(TOPIC, handle.saturating_add(1000))].into(),
		&Entries::new(),
	);
}

fn event_id(n: u64) -> OwnedEventId {
	format!("$e{n}:x")
		.try_into()
		.expect("a valid event id")
}

async fn taken(services: &Services, legacy: &Legacy) -> Result<Filed, String> {
	let filed = census(services, legacy).map_ok(filed).await;

	text(filed)
}

fn filed(census: Census) -> Filed {
	let rooms = census
		.rooms
		.into_iter()
		.map(|(room_id, Room { handles, pointer })| (room_id, handles, pointer))
		.collect();

	Filed {
		rooms,
		unplaced: census.unplaced,
		damaged: census.damaged,
		ceiling: census.ceiling,
	}
}
