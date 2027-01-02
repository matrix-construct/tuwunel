//! Tests the reads of a room's current state.
//!
//! A room's rows come from live writes, and a test damages or adds single rows
//! after them.

use std::pin::pin;

use futures::{Stream, TryStreamExt, future::join};
use ruma::{RoomId, events::StateEventType, room_id};
use tuwunel_core::{Result, config::Figment, itertools::Itertools, utils::IterStream};
use tuwunel_matrix::TypeStateKey;

use super::version_key;
use crate::{
	Services,
	rooms::{
		manifold::{
			At,
			key::encoded_cmp,
			tests::{
				collected, damage_checked,
				oracle::cell,
				writer::{chain_version, commit_cell, position, write_rows},
			},
		},
		short::{ShortEventId, ShortStateHash},
	},
	test_utils::fixture,
};

const CURRENT: &str = "roomcell_shorteventid";

const T: &str = "t";

/// The current state holds the cells the chain holds at the room's pointer.
///
/// Its keys end at the state key, so an empty one comes first in its type and a
/// shorter one before its extensions, which a version's rows order the other way.
/// A read of one type takes none of a type that extends it.
#[tokio::test]
async fn current_state_reads_as_the_chain_at_the_pointer() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let manifold = &services.manifold;
	let room_id = room_id!("!p:x");
	let cells = [(T, "aa", 1), (T, "", 2), ("ta", "a", 3), (T, "a", 4), ("t2", "a", 5)];
	let pointer = committed(services, room_id, &cells).await?;
	let keys: Vec<_> = services.db[CURRENT]
		.raw_keys_prefix(&version_key(room_id))
		.map_ok(ToOwned::to_owned)
		.try_collect()
		.await?;

	let expected: [&[u8]; 6] = [
		b"!p:x\xFF",
		b"!p:x\xFFt2\xFFa",
		b"!p:x\xFFta\xFFa",
		b"!p:x\xFFt\xFF",
		b"!p:x\xFFt\xFFa",
		b"!p:x\xFFt\xFFaa",
	];

	assert_eq!(keys, expected, "the keys as stored");

	let (version, current) = current(services, room_id).await?;
	let current: Vec<_> = current.try_collect().await?;
	let in_version_order = current
		.iter()
		.cloned()
		.sorted_by(|(a, _), (b, _)| encoded_cmp(a, b))
		.collect_vec();

	let at_pointer: Vec<_> = manifold
		.version_full(&chain_version(room_id, pointer))
		.try_collect()
		.await?;

	let expected = [("t2", "a", 5), ("ta", "a", 3), (T, "", 2), (T, "a", 4), (T, "aa", 1)]
		.map(|(kind, state_key, event)| (cell(kind, state_key), event));

	assert_eq!(version, pointer, "the version the current state is");
	assert_eq!(current, expected, "its cells, in the order of their keys");
	assert_eq!(in_version_order, at_pointer, "are those of the chain at the pointer");

	let kind = StateEventType::from(T);
	let of_type: Vec<_> = manifold
		.current_type(room_id, &kind)
		.await?
		.expect("the room has current state")
		.try_collect()
		.await?;

	assert_eq!(
		of_type,
		[("", 2), ("a", 4), ("aa", 1)].map(|(state_key, event)| (state_key.into(), event)),
		"one type's cells"
	);

	let held = manifold.current_get(room_id, &kind, "aa").await?;
	let absent = manifold.current_get(room_id, &kind, "b").await?;

	assert_eq!((held, absent), (Some(1), None), "a cell the state holds, and one it lacks");

	Ok(())
}

/// A version row with no cell after it is a state that holds nothing.
///
/// Each read outlives the room, type and version it was given.
#[tokio::test]
async fn a_header_with_no_cells_reads_as_an_empty_state() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let manifold = &services.manifold;
	let room_id = room_id!("!e:x");
	let handle = position(services);

	write_rows(services, room_id, At::Chain(handle), &[]);
	services.db[CURRENT].insert(&version_key(room_id), handle.to_be_bytes());

	let (full, of_type, of_version) = {
		let version = chain_version(room_id, handle);
		let kind = StateEventType::from(T);
		let full = manifold.current_full(&version.room_id).await?;
		let of_type = manifold
			.current_type(&version.room_id, &kind)
			.await?;

		(full, of_type, manifold.version_full_current(&version))
	};

	let (version, full) = full.expect("a version row alone is a current state");
	let of_type = of_type.expect("and one to a read of a type");

	assert_eq!(version, handle, "the version the empty state is");
	assert_eq!(collected(full).await, [], "the whole state's cells");
	assert_eq!(collected(of_type).await, [], "one type's cells");
	assert_eq!(collected(of_version).await, [], "the version's cells");

	Ok(())
}

/// Cells without a version row are no current state.
///
/// A read by version answers from the version's own rows then, which hold another
/// event than the loose cell does.
#[tokio::test]
async fn a_missing_header_reads_as_no_current_state() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let manifold = &services.manifold;
	let room_id = room_id!("!m:x");
	let pointer = committed(services, room_id, &[(T, "a", 1)]).await?;

	services.db[CURRENT].remove(&version_key(room_id));
	insert_cell(services, room_id, b"t\xFFa", &9_u64.to_be_bytes());

	let kind = StateEventType::from(T);
	let full = manifold.current_full(room_id).await?;
	let of_type = manifold.current_type(room_id, &kind).await?;
	let of_version = manifold.version_full_current(&chain_version(room_id, pointer));

	assert!(full.is_none(), "the cells are read as a current state");
	assert!(of_type.is_none(), "one type's cells are read as current");
	assert_eq!(
		collected(of_version).await,
		[Some((cell(T, "a"), 1))],
		"the version reads its own rows"
	);

	Ok(())
}

/// A damaged version row fails every read that needs it, while a damaged cell
/// gives one error and leaves the cells after it readable.
///
/// A key must hold a type and a state key, so one cut before its state key and
/// two with a field too many are damage.
#[tokio::test]
async fn a_damaged_row_is_an_error() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let manifold = &services.manifold;
	let room_id = room_id!("!d:x");
	let kind = StateEventType::from(T);
	let cells = [(T, "", 1), (T, "a", 2), (T, "aa", 3), (T, "c", 4)];
	let pointer = committed(services, room_id, &cells).await?;
	let header = version_key(room_id);

	services.db[CURRENT].insert(&header, [1_u8; 7]);

	let full = manifold.current_full(room_id).await.map(drop);
	let of_type = manifold
		.current_type(room_id, &kind)
		.await
		.map(drop);

	let of_version = manifold.version_full_current(&chain_version(room_id, pointer));

	assert_eq!(damage_checked(full), None, "a damaged version row fails the full read");
	assert_eq!(damage_checked(of_type), None, "and the read of a type");
	assert_eq!(
		collected(of_version).await,
		[None],
		"and it is the one answer of the read by version"
	);

	services.db[CURRENT].insert(&header, pointer.to_be_bytes());

	insert_cell(services, room_id, b"t\xFFb", &[1, 2, 3]);
	for key in [b"t".as_slice(), b"t\xFFa\xFF", b"t\xFFa\xFFb"] {
		insert_cell(services, room_id, key, &9_u64.to_be_bytes());
	}

	let (_, full) = current(services, room_id).await?;
	let of_type = manifold
		.current_type(room_id, &kind)
		.await?
		.expect("the room has current state");

	let read = |state_key: &str, event| Some((cell(T, state_key), event));

	assert_eq!(
		collected(full).await,
		[None, read("", 1), read("a", 2), read("aa", 3), None, None, None, read("c", 4)],
		"each damaged row is an error in its place, and the cells after it are read"
	);

	let read = |state_key: &str, event| Some((state_key.into(), event));

	assert_eq!(
		collected(of_type).await,
		[read("", 1), read("a", 2), read("aa", 3), None, None, None, read("c", 4)],
		"and likewise among one type's cells"
	);

	assert_eq!(
		damage_checked(manifold.current_get(room_id, &kind, "b").await),
		None,
		"a point read of a damaged value is an error"
	);

	Ok(())
}

/// A read never yields the version row as a cell, nor takes a cell for it.
///
/// A cell whose type and state key are both empty has the next key after the
/// version row's, one separator longer.
#[tokio::test]
async fn the_version_row_is_never_a_cell() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room_id = room_id!("!g:x");
	let pointer = committed(services, room_id, &[("", "", 7)]).await?;
	let (version, cells) = current(services, room_id).await?;

	assert_eq!(version, pointer, "the version row names the pointer");
	assert_eq!(
		collected(cells).await,
		[Some((cell("", ""), 7))],
		"the cell is read once, and the version row never as one"
	);

	Ok(())
}

/// A read stopped between the version row and the first cell sees one state,
/// whatever is committed meanwhile.
///
/// The version and the cell it gives are the older pair, by version and by room.
#[tokio::test]
async fn a_parked_read_sees_one_version() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let manifold = &services.manifold;
	let room_id = room_id!("!r:x");
	let first = committed(services, room_id, &[(T, "a", 1)]).await?;
	let version = chain_version(room_id, first);
	let read = collected(manifold.version_full_current(&version));
	let (cells, second) = overtaken(services, room_id, 2, pin!(read)).await?;

	assert_eq!(cells, [Some((cell(T, "a"), 1))], "the version's own cell");

	let read = async {
		let (version, cells) = current(services, room_id).await?;
		let cells = collected(cells).await;

		Ok((version, cells))
	};

	let (answer, third): (Result<_>, _) = overtaken(services, room_id, 3, pin!(read)).await?;

	assert_eq!(
		answer?,
		(second, vec![Some((cell(T, "a"), 2))]),
		"the version and the cell are of one state"
	);

	assert!(third > second, "a later state was committed while the read waited");

	Ok(())
}

/// Commits each cell in a write of its own, and returns the last state.
///
/// Each write leaves the cells of the earlier ones in place, so the last state
/// holds them all.
async fn committed(
	services: &Services,
	room_id: &RoomId,
	cells: &[(&str, &str, ShortEventId)],
) -> Result<ShortStateHash> {
	cells
		.iter()
		.try_stream()
		.try_fold(0, async |_, &(kind, state_key, event)| {
			commit_cell(services, room_id, kind, state_key, event).await
		})
		.await
}

/// Reads a room's current state, which it must have.
///
/// A failed read is an error, and a room with no version row panics.
async fn current<'a>(
	services: &'a Services,
	room_id: &RoomId,
) -> Result<(
	ShortStateHash,
	impl Stream<Item = Result<(TypeStateKey, ShortEventId)>> + use<'a>,
)> {
	let current = services.manifold.current_full(room_id).await?;

	Ok(current.expect("the room has current state"))
}

/// Writes one row after the room's version row.
///
/// The key's end and the value are raw, so a test can store a row that no writer
/// would.
fn insert_cell(services: &Services, room_id: &RoomId, key: &[u8], value: &[u8]) {
	let key = [&*version_key(room_id), key].concat();

	services.db[CURRENT].insert(&key, value);
}

/// Commits the cell's next event while a read waits between the version row and
/// the first cell.
///
/// Returns the read's answer and the state the commit gave the room. The read must
/// be one that stops there, or the wait for it panics.
async fn overtaken<Read>(
	services: &Services,
	room_id: &RoomId,
	event: ShortEventId,
	read: Read,
) -> Result<(Read::Output, ShortStateHash)>
where
	Read: Future,
{
	let park = &services.manifold.current_park;
	let held = park.hold().await;
	let commit = async {
		park.reached().await;

		let state = commit_cell(services, room_id, T, "a", event).await;

		drop(held);
		state
	};

	let (answer, state) = join(read, commit).await;

	Ok((answer, state?))
}
