mod crash;
mod events;
mod matrix;
mod rows;
mod versions;

use std::collections::BTreeMap;

use futures::TryFutureExt;
use ruma::RoomId;
use serde_json::{Map, Value as JsonValue};
use tuwunel_core::Result;
use tuwunel_database::{Interfix, KeyBuf, serialize_key};
use tuwunel_matrix::TypeStateKey;

use super::{
	rows::{CURRENT, POINTER},
	versions::META,
	walk,
};
use crate::{
	Services,
	rooms::manifold::{
		index::{Changed, Value as IndexValue},
		key::{CurrentVersionKey, IndexKey, MainKey, Position, SideKey},
		meta::{Kind, Meta},
		tests::{oracle::Oracle, rows::store},
	},
	test_utils::{caught, without_admin_room as config},
};

const EVENT_IDS: &str = "shorteventid_eventid";
const OUTLIERS: &str = "eventid_outlierpdu";

type Counts = BTreeMap<&'static str, u64>;

type JsonObject = Map<String, JsonValue>;

// A walk's counts, or its failure as text, so a case asserts the whole result.
type Walked = Result<Counts, String>;

/// Runs the walk and counts its findings by kind.
///
/// A walk that fails or panics answers its message, so a case asserts the
/// whole result and a panic fails at the case that caused it.
async fn counts(services: &Services) -> Walked {
	caught(walk(services, 8))
		.map_ok(|summary| summary.counts)
		.await
}

fn found<const KINDS: usize>(counts: [(&'static str, u64); KINDS]) -> Walked {
	Ok(Counts::from(counts))
}

/// Stores a random history in `room_id`, points the room at its newest chain
/// version, and stores every event its rows name.
///
/// Every event a cell row names is then stored under the room and cell the
/// row identifies, so a clean history passes each event check.
fn history(services: &Services, room_id: &RoomId) -> Result<Oracle> {
	let oracle = stored(services, room_id)?;

	point(services, &oracle)?;
	store_events(services, &oracle);
	Ok(oracle)
}

fn stored(services: &Services, room_id: &RoomId) -> Result<Oracle> {
	let oracle = Oracle::random(room_id, 1000, 1, 200);

	store(&services.manifold, &oracle)?;
	Ok(oracle)
}

fn point(services: &Services, oracle: &Oracle) -> Result {
	let newest = oracle
		.chain_at(u64::MAX)
		.expect("the history holds a chain version");

	point_at(services, oracle.room_id(), newest)
}

/// Sets a room's pointer and its current state's version row to one handle.
///
/// A test then shows the pointer's fault alone, never a disagreement between the
/// two.
fn point_at(services: &Services, room_id: &RoomId, handle: u64) -> Result {
	let handle = handle.to_be_bytes();

	services.db[POINTER].insert(room_id.as_bytes(), handle);
	services.db[CURRENT].insert(&current_key(room_id)?, handle);

	Ok(())
}

fn current_key(room_id: &RoomId) -> Result<KeyBuf> {
	let key: CurrentVersionKey<'_> = (room_id, Interfix);

	serialize_key(key)
}

/// Stores an event for every value an oracle's rows name.
///
/// A removal names no event, so it stores none.
fn store_events(services: &Services, oracle: &Oracle) {
	let events = oracle
		.handles()
		.flat_map(|handle| oracle.rows(handle))
		.filter_map(|(cell, event)| event.map(|event| (cell, event)));

	for ((kind, state_key), event) in events {
		store_event(services, event, oracle.room_id(), &kind.to_cow_str(), Some(state_key));
	}
}

/// Stores an event of a cell in `room_id` under `shorteventid`, as an outlier.
///
/// An event given no state key is stored without one.
fn store_event(
	services: &Services,
	shorteventid: u64,
	room_id: &RoomId,
	kind: &str,
	state_key: Option<&str>,
) {
	let event_id = event_id(shorteventid);
	let state_key = state_key.map(|state_key| ("state_key", state_key));
	let event: JsonObject =
		[("event_id", event_id.as_str()), ("room_id", room_id.as_str()), ("type", kind)]
			.into_iter()
			.chain(state_key)
			.map(|(field, value)| (field.to_owned(), value.into()))
			.collect();

	let event = JsonValue::from(event).to_string();

	services.db[EVENT_IDS].insert(&shorteventid.to_be_bytes(), event_id.as_bytes());
	services.db[OUTLIERS].insert(event_id.as_bytes(), event.as_bytes());
}

fn event_id(shorteventid: u64) -> String { format!("$m{shorteventid}:x") }

fn continued_group(oracle: &Oracle) -> (u64, u64) {
	oracle
		.tails()
		.next()
		.expect("the history continues a group")
}

fn restore_meta(services: &Services, oracle: &Oracle, handle: u64) {
	put_meta(services, handle, oracle.room_id(), oracle.kind(handle));
}

fn put_meta(services: &Services, handle: u64, room_id: &RoomId, kind: Kind) {
	services.db[META].insert(&handle.to_be_bytes(), Meta { room_id, kind }.encode());
}

fn main_key(room_id: &RoomId, (kind, state_key): &TypeStateKey, position: u64) -> Result<KeyBuf> {
	let key: MainKey<'_> = (room_id, &kind.to_cow_str(), state_key, Position(position));

	serialize_key(key)
}

fn side_key(
	room_id: &RoomId,
	group: u64,
	(kind, state_key): &TypeStateKey,
	position: u64,
) -> Result<KeyBuf> {
	let key: SideKey<'_> = (room_id, group, &kind.to_cow_str(), state_key, Position(position));

	serialize_key(key)
}

fn index_key(room_id: &RoomId, position: u64) -> Result<KeyBuf> {
	let key: IndexKey<'_> = (room_id, Position(position));

	serialize_key(key)
}

/// Encodes a sparse index row naming `cells` in their order.
///
/// A cell given twice is named twice, as a damaged row may name it.
fn index_value<'a, Cells>(cells: Cells) -> IndexValue
where
	Cells: IntoIterator<Item = &'a TypeStateKey>,
{
	let cells = cells
		.into_iter()
		.map(|(kind, state_key)| (kind.to_cow_str(), state_key.as_str()));

	Changed::encode(cells)
}
