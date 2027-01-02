//! Tests what the reads of a room's current state answer where it is missing or
//! damaged.
//!
//! A room without a state pointer and a room that lacks a cell each give a read of
//! one cell a not-found error. A pointer whose state has no rows is a lost state, and
//! gives a database error.

use futures::{Stream, StreamExt, TryStreamExt};
use ruma::{EventId, OwnedEventId, RoomId, events::StateEventType, room_id};
use serde_json::{Value as JsonValue, json};
use tuwunel_core::{
	Error, Result,
	utils::{IterStream, stream::ReadyExt},
};
use tuwunel_database::{Interfix, serialize_key};
use tuwunel_matrix::{Event, room::state::resolution::StateMap};

use super::super::Service;
use crate::{
	Services,
	rooms::manifold::tests::writer::current_rows_of,
	test_utils::{
		alice, fixture, save_room_state, set_room_state, state_pointer, store_state_event,
		without_admin_room,
	},
};

const CURRENT: &str = "roomcell_shorteventid";
const MAIN: &str = "roomcellposition_shorteventid";

const CUSTOM: &str = "org.example.cell";

// Far above any count a test store reaches, so it names no version.
const UNPLACED: u64 = 1 << 40;

type State = StateMap<OwnedEventId>;

/// A room without current state fails every read as it did before the rows were
/// read.
///
/// A read of one cell gives the state pointer's not-found error, and each stream
/// one error of its own. A purge whose scan met a damaged key leaves the room's
/// cells, and so does a room with cells alone, yet no read takes them for its
/// state.
#[tokio::test]
async fn a_room_without_state_reads_as_an_error() -> Result {
	let Some(fixture) = fixture(without_admin_room()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let never = room_id!("!never:localhost");
	let (purged, torn) = (room_id!("!purged:localhost"), room_id!("!torn:localhost"));
	let loose = room_id!("!loose:localhost");
	let damaged: &[&[u8]] = &[torn.as_bytes(), b"\xFFt\xFFa\xFF", &[1, 2, 3]];

	for room_id in [purged, torn] {
		let state = stored(services, room_id, &["a"]).await?;

		save_room_state(services, room_id, &state).await?;
	}

	services.db[MAIN].insert(&damaged.concat(), b"");

	for room_id in [purged, torn] {
		purge(services, room_id).await?;

		assert_eq!(state_pointer(services, room_id), None, "{room_id} keeps its pointer");
	}

	let held = stored(services, loose, &["a"]).await?;
	let cells = services
		.short
		.get_or_create_short_state(&held)
		.await?;

	for ((kind, state_key), shorteventid) in cells {
		let key = serialize_key((loose, kind, state_key))?;

		services.db[CURRENT].insert(&key, shorteventid.to_be_bytes());
	}

	for (room_id, count) in [(never, 0), (purged, 0), (torn, 2), (loose, 2)] {
		let accessor = &services.state_accessor;

		let cell = cell_reads(accessor, room_id, &StateEventType::RoomCreate).await;

		assert_eq!(cell.map(not_found), [true; 3], "{room_id}'s create is read");
		assert_eq!(lone_errors(accessor, room_id).await, [true; 5], "{room_id}'s state is read");

		let (version, cells) = current_rows_of(services, room_id).await?;

		assert_eq!((version, cells.len()), (None, count), "{room_id}'s version row and cells");
	}

	Ok(())
}

/// A pointer whose current state has no rows is a lost state to every read.
///
/// The startup migration leaves one where it could not migrate the pointer's state.
/// A read of one cell then gives a database error and never the not-found error of
/// a room that lacks the cell, which a caller takes for an answer.
#[tokio::test]
#[tracing::instrument(level = "debug", skip_all)]
async fn a_lost_state_never_reads_as_an_absent_cell() -> Result {
	let Some(fixture) = fixture(without_admin_room()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let accessor = &services.state_accessor;
	let room_id = room_id!("!lost:localhost");
	let (create, acl) = (&StateEventType::RoomCreate, &StateEventType::RoomServerAcl);
	let state = stored(services, room_id, &["a"]).await?;

	save_room_state(services, room_id, &state).await?;

	let lacking = cell_reads(accessor, room_id, acl).await;

	set_room_state(services, room_id, UNPLACED).await;

	let lost = cell_reads(accessor, room_id, create).await;
	let lost_acl = cell_reads(accessor, room_id, acl).await;
	let streams = lone_errors(accessor, room_id).await;

	assert_eq!(lacking.map(not_found), [true; 3], "a cell the room lacks is not found");
	assert_eq!(lost.map(missing), [true; 3], "a cell of the lost state is an error");
	assert_eq!(lost_acl.map(missing), [true; 3], "and so is one the lost state lacked");
	assert_eq!(streams, [true; 5], "and so is every stream");

	Ok(())
}

/// A room that gains state again after its purge reads as the new state alone.
///
/// The old state held three custom cells that the new one lacks.
#[tokio::test]
async fn a_rejoined_room_reads_only_its_new_state() -> Result {
	let Some(fixture) = fixture(without_admin_room()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let accessor = &services.state_accessor;
	let room_id = room_id!("!again:localhost");
	let custom = StateEventType::from(CUSTOM);
	let first = stored(services, room_id, &["a", "aa", ""]).await?;
	let again: State = first
		.iter()
		.filter(|((kind, _), _)| kind.ne(&custom))
		.map(|(key, event_id)| (key.clone(), event_id.clone()))
		.collect();

	save_room_state(services, room_id, &first).await?;
	purge(services, room_id).await?;
	save_room_state(services, room_id, &again).await?;

	let full: State = accessor
		.room_state_full(room_id)
		.ready_filter_map(Result::ok)
		.map(|(key, pdu)| (key, pdu.event_id().to_owned()))
		.collect()
		.await;

	let keys = accessor.room_state_keys(room_id, &custom);
	let keyed = accessor.room_state_keys_with_ids(room_id, &custom);
	let pdus = accessor.room_state_type_pdus(room_id, &custom);

	assert_eq!(full, again, "the whole state is the new one");
	assert_eq!(keys.count().await, 0, "an old cell's key is read");
	assert_eq!(keyed.count().await, 0, "an old cell's event ID is read");
	assert_eq!(pdus.count().await, 0, "an old cell's event is read");

	Ok(())
}

/// A version row that does not decode is an error to every read of a type or of
/// the whole state.
///
/// The admin room-state command and route read the whole state, and must not show
/// such a room as an empty one.
#[tokio::test]
async fn a_damaged_version_row_is_an_error_to_each_stream() -> Result {
	let Some(fixture) = fixture(without_admin_room()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room_id = room_id!("!damaged:localhost");
	let state = stored(services, room_id, &["a"]).await?;

	save_room_state(services, room_id, &state).await?;
	services.db[CURRENT].insert(&serialize_key((room_id, Interfix))?, [1_u8; 7]);

	let errors = lone_errors(&services.state_accessor, room_id).await;

	assert_eq!(errors, [true; 5], "a stream reads the room's state");

	Ok(())
}

/// Stores a room's create and one custom event per state key.
///
/// Returns the state that holds them. Every event ID names its room, so no two
/// rooms of a test share an event.
#[tracing::instrument(level = "debug", skip_all)]
async fn stored(services: &Services, room_id: &RoomId, state_keys: &[&str]) -> Result<State> {
	let custom = StateEventType::from(CUSTOM);
	let create = (&StateEventType::RoomCreate, "");
	let room = room_id.as_str().trim_start_matches('!');

	state_keys
		.iter()
		.map(|state_key| (&custom, *state_key))
		.chain([create])
		.enumerate()
		.try_stream()
		.and_then(async |(index, cell)| {
			let event_id = EventId::parse(format!("${index}_{room}"))?;

			store_state_event(services, room_id, &event_id, alice(), cell, &json!({})).await
		})
		.try_collect()
		.await
}

/// Purges a room as an admin's delete does.
///
/// The delete logs a failed scan of the room's rows and does not return it.
#[tracing::instrument(level = "debug", skip_all)]
async fn purge(services: &Services, room_id: &RoomId) -> Result {
	let lock = services.state.mutex.lock(room_id).await;
	let force = false;

	services
		.delete
		.delete_room(room_id, force, lock)
		.await
		.map(drop)
}

/// Reads one cell with an empty state key by its event ID, its event and its
/// content.
///
/// Only the errors matter to the tests here, so each answer is dropped.
#[tracing::instrument(level = "debug", skip_all)]
async fn cell_reads(
	accessor: &Service,
	room_id: &RoomId,
	event_type: &StateEventType,
) -> [Result; 3] {
	let event_id = accessor
		.room_state_get_id(room_id, event_type, "")
		.await;

	let pdu = accessor
		.room_state_get(room_id, event_type, "")
		.await;

	let content = accessor
		.room_state_get_content::<JsonValue>(room_id, event_type, "")
		.await;

	[event_id.map(drop), pdu.map(drop), content.map(drop)]
}

fn not_found(read: Result) -> bool { read.is_err_and(|error| error.is_not_found()) }

/// Reports which streams yield one error and nothing else.
///
/// They are the events, keys with IDs and keys of the create's type, then the
/// keyed events and the events of the whole state.
#[tracing::instrument(level = "trace", skip_all)]
async fn lone_errors(accessor: &Service, room_id: &RoomId) -> [bool; 5] {
	let create = &StateEventType::RoomCreate;

	let of_type = lone_error(accessor.room_state_type_pdus(room_id, create)).await;
	let keys_with_ids = lone_error(accessor.room_state_keys_with_ids(room_id, create)).await;
	let keys = lone_error(accessor.room_state_keys(room_id, create)).await;
	let full = lone_error(accessor.room_state_full(room_id)).await;
	let pdus = lone_error(accessor.room_state_full_pdus(room_id)).await;

	[of_type, keys_with_ids, keys, full, pdus]
}

#[tracing::instrument(level = "trace", skip_all)]
async fn lone_error<T>(items: impl Stream<Item = Result<T>>) -> bool {
	let items: Vec<_> = items.map_ok(drop).collect().await;

	items.len() == 1 && items.into_iter().all(missing)
}

fn missing(read: Result) -> bool {
	matches!(
		read,
		Err(Error::Database(message)) if message.starts_with("Missing state for"),
	)
}
