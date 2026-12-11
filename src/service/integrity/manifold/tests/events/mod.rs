use ruma::room_id;
use tuwunel_core::{Result, itertools::Itertools};
use tuwunel_matrix::TypeStateKey;

use super::{
	OUTLIERS, config, counts, event_id, found, history, main_key, point, side_key, store_event,
};
use crate::{
	integrity::manifold::{
		events::EVENT_IDS,
		rows::{MAIN, POINTER, SIDE},
	},
	rooms::manifold::{key::encode_cell, meta::Kind, tests::oracle::Oracle},
	test_utils::fixture,
};

// The cases' own events, above every event the oracle draws.
const ELSEWHERE: u64 = 100_001;
const UNSTORED: u64 = 100_002;
const PDU_IDS: &str = "eventid_pduid";

// A row naming an event: its version, its cell and the event.
type Named<'a> = (u64, &'a TypeStateKey, u64);

#[tokio::test]
async fn rows_name_events_of_their_cells() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let oracle = history(services, room_id!("!e:x"))?;
	let room_id = oracle.room_id();
	let named = named_events(&oracle).collect_vec();

	assert_eq!(
		counts(services).await,
		found([]),
		"a history whose rows name stored events of their own cells holds no fault",
	);

	let event_at_other_key = |cell: &TypeStateKey| {
		named
			.iter()
			.find(|(_, other, _)| other.0 == cell.0 && other.1 != cell.1)
			.map(|&(_, _, other)| other)
	};

	let (version, cell, event, other) = named
		.iter()
		.filter(|&&(version, ..)| oracle.kind(version) == Kind::Chain)
		.find_map(|&(version, cell, event)| {
			event_at_other_key(cell).map(|other| (version, cell, event, other))
		})
		.expect("the history holds events of one type under two state keys");

	let key = main_key(room_id, cell, version)?;

	services.db[MAIN].insert(&key, encode_cell(Some(other)));
	assert_eq!(
		counts(services).await,
		found([("misfiled-event", 1)]),
		"a chain row naming an event of its type under another state key is reported",
	);

	let other_type = named
		.iter()
		.find(|(_, named, _)| named.0 != cell.0 && named.1 == cell.1)
		.map(|&(_, _, other)| other)
		.expect("the history holds events of two types under one state key");

	services.db[MAIN].insert(&key, encode_cell(Some(other_type)));
	assert_eq!(
		counts(services).await,
		found([("misfiled-event", 1)]),
		"a chain row naming an event of its state key under another type is reported",
	);

	services.db[MAIN].insert(&key, encode_cell(Some(UNSTORED)));
	assert_eq!(
		counts(services).await,
		found([("missing-event", 1)]),
		"a chain row naming an unstored event is reported in a room with a pointer",
	);

	services.db[POINTER].remove(room_id.as_bytes());
	assert_eq!(
		counts(services).await,
		found([]),
		"a chain row naming an unstored event is not reported in a room with no pointer",
	);

	point(services, &oracle);
	services.db[MAIN].insert(&key, encode_cell(Some(event)));

	let (side, group, side_cell, side_event) = named
		.iter()
		.find_map(|&(version, cell, event)| match oracle.kind(version) {
			| Kind::Side { group, .. } => Some((version, group, cell, event)),
			| Kind::Chain => None,
		})
		.expect("the history holds a side row naming an event");

	let side_key = side_key(room_id, group, side_cell, side)?;
	let (kind, state_key) = side_cell;

	store_event(services, ELSEWHERE, room_id!("!other:x"), &kind.to_cow_str(), Some(state_key));
	services.db[SIDE].insert(&side_key, encode_cell(Some(ELSEWHERE)));
	assert_eq!(
		counts(services).await,
		found([("misfiled-event", 1)]),
		"a side row naming an event of its cell in another room is reported",
	);

	services.db[SIDE].insert(&side_key, encode_cell(Some(side_event)));

	let rows = named
		.iter()
		.filter(|&&(_, _, other)| other == event)
		.count();

	let rows = u64::try_from(rows)?;

	let (kind, state_key) = cell;
	let restore = || store_event(services, event, room_id, &kind.to_cow_str(), Some(state_key));

	services.db[EVENT_IDS].insert(&event.to_be_bytes(), [0xFF]);
	assert_eq!(
		counts(services).await,
		found([("unreadable-event", rows)]),
		"every row naming an event whose id does not decode is reported",
	);

	let stored_id = event_id(event);

	restore();
	services.db[OUTLIERS].insert(stored_id.as_bytes(), b"{}");
	assert_eq!(
		counts(services).await,
		found([("unreadable-event", rows)]),
		"every row naming an event whose stored copy does not decode is reported",
	);

	services.db[OUTLIERS].remove(stored_id.as_bytes());
	services.db[PDU_IDS].insert(stored_id.as_bytes(), [0x01; 3]);
	assert_eq!(
		counts(services).await,
		found([("malformed-mapping", rows)]),
		"every row naming an event whose timeline mapping does not decode is reported",
	);

	Ok(())
}

fn named_events(oracle: &Oracle) -> impl Iterator<Item = Named<'_>> {
	oracle.handles().flat_map(move |version| {
		oracle
			.rows(version)
			.iter()
			.filter_map(move |(cell, event)| Some((version, cell, (*event)?)))
	})
}
