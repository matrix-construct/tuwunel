//! The snapshots something still names, each filed under the room its root's
//! create event names.
//!
//! Room pointers, event rows, state memos and sync connections are read whole;
//! a snapshot none of them names is left behind. A room pointing at a snapshot
//! no pointed room claims adopts its state, while the snapshot stays where its
//! root puts it.

#[cfg(test)]
mod tests;

use std::{
	collections::{BTreeMap, BTreeSet},
	iter::once,
	ops::ControlFlow::{self, Break, Continue},
	str::from_utf8,
};

use futures::{TryFutureExt, TryStreamExt, stream::unfold};
use ruma::{OwnedRoomId, RoomId, events::StateEventType};
use serde::Deserialize;
use tokio::task::consume_budget;
use tuwunel_core::{
	Err, Result,
	utils::{BoolExt, IterStream, TryReadyExt},
};
use tuwunel_database::{Cbor, deserialize_from_slice};

use super::legacy::{Layer, Legacy, first_visit};
use crate::{
	Services,
	integrity::{
		ScanExt,
		short_ids::{
			short_of,
			state::{compress_state_event, parse_compressed_state_event},
		},
	},
	rooms::{
		short::{ShortStateHash, ShortStateKey},
		state::event_row::State as EventState,
		timeline::Unread,
	},
	sync::Connection,
};

const POINTERS: &str = "roomid_shortstatehash";
const EVENT_ROWS: &str = "shorteventid_shortstatehash";
const MEMOS: &str = "eventid_resolvedstate";
const CONNECTIONS: &str = "userdeviceconnid_conn";

type Pointers = BTreeMap<OwnedRoomId, ShortStateHash>;

// A layer's root, or none when the walk to it fails.
type Roots = BTreeMap<ShortStateHash, Option<ShortStateHash>>;

// A walk toward a root: the layer to read next and the layers read so far.
type Climb = (Option<ShortStateHash>, BTreeSet<ShortStateHash>);

// Where a walk toward a root ended: the root, if any, and the layers it read.
type Ended = (Option<ShortStateHash>, BTreeSet<ShortStateHash>);

// A step of that walk: it goes on, or ends carrying the root it reached, if
// any, and the handles it read.
type Step = ControlFlow<Ended>;

// What a layer's parent read reaches: the parent to read next, or the root the
// walk ends at, if any.
type Reached = ControlFlow<Option<ShortStateHash>, ShortStateHash>;

/// The snapshots the migration carries, grouped by the room each names.
///
/// A reference row that does not decode, or names handle 0 outside a sync
/// connection, is counted once in `damaged`, apart from the snapshots counted
/// in `unplaced`.
pub struct Census {
	/// Each room's referenced snapshots and pointer.
	pub rooms: BTreeMap<OwnedRoomId, Room>,

	/// Referenced snapshots whose room does not read.
	///
	/// One a room adopts still counts here when its root names no room: the
	/// room carries its state, and its handle names no version.
	pub unplaced: u64,

	/// Reference rows that do not decode, or name handle 0 outside a sync
	/// connection.
	pub damaged: u64,

	/// The highest handle a room's snapshots place at; every drawn position
	/// must exceed it.
	pub ceiling: ShortStateHash,

	/// Layers the placement walk read and memoised: each referenced handle's
	/// and its ancestors'.
	pub layers: u64,
}

/// One room's referenced snapshots and its pointer.
///
/// A room keeps its pointer even when the snapshot it names is filed under
/// another room, the one that snapshot's root names. When that room has no
/// pointer, or the root names none, the pointing room adopts the state.
#[derive(Default)]
pub struct Room {
	/// In ascending order.
	pub handles: Vec<ShortStateHash>,

	/// The room's pointer, whether or not its snapshot places in this room; a
	/// pointer of 0 names none.
	pub pointer: Option<ShortStateHash>,

	/// Whether the pointer's snapshot reaches a root but no room with a pointer
	/// claims it, so this room takes a copy of its state.
	pub adopted: bool,
}

#[derive(Default)]
struct References {
	handles: BTreeSet<ShortStateHash>,
	pointers: Pointers,
	damaged: u64,
}

// Each layer's root and each root's room, failures included, so no later
// snapshot repeats a walk or a lookup.
#[derive(Default)]
struct Placement {
	roots: Roots,
	rooms: BTreeMap<ShortStateHash, Option<OwnedRoomId>>,
}

#[derive(Deserialize)]
struct Located {
	room_id: Option<OwnedRoomId>,
}

/// Reads every reference to a legacy snapshot and files each snapshot by room.
///
/// A snapshot's room is the one its root layer's create event names, so a
/// pointer may name a snapshot of another room. The pointer stays with its own
/// room, which adopts the state when no room with a pointer claims the
/// snapshot.
///
/// # Errors
///
/// When a read fails, or the create event's state key does not decode.
#[tracing::instrument(level = "debug", skip_all)]
pub async fn census(services: &Services, legacy: &Legacy) -> Result<Census> {
	let create = match legacy
		.shortstatekey(&StateEventType::RoomCreate, "")
		.await?
	{
		| Layer::Found(short) => Some(short),
		| Layer::Missing => None,
		| Layer::Malformed =>
			return Err!(Database(
				"The legacy state key of the room create event does not decode."
			)),
	};

	let References { handles, pointers, damaged } = references(services).await?;
	let census = Census {
		rooms: BTreeMap::new(),
		unplaced: 0,
		damaged,
		ceiling: 0,
		layers: 0,
	};

	handles
		.into_iter()
		.try_stream()
		.try_fold((Placement::default(), census), async |(placement, census), handle| {
			place(services, legacy, create, placement, handle)
				.map_ok(|(placement, room_id)| (placement, filed(census, handle, room_id)))
				.await
		})
		.map_ok(|(placement, census)| with_pointers(placement, census, pointers))
		.await
}

async fn references(services: &Services) -> Result<References> {
	let references = scan(services, POINTERS, References::default(), pointer).await?;
	let references = scan(services, EVENT_ROWS, references, event_row).await?;
	let references = scan(services, MEMOS, references, memo).await?;

	scan(services, CONNECTIONS, references, connection).await
}

async fn scan(
	services: &Services,
	column: &str,
	references: References,
	read: fn(References, &[u8], &[u8]) -> References,
) -> Result<References> {
	services.db[column]
		.raw_scan()
		.scanned(&services.server)
		.ready_try_fold(references, |references, (key, value)| Ok(read(references, key, value)))
		.await
}

fn pointer(references: References, key: &[u8], value: &[u8]) -> References {
	let room_id = from_utf8(key)
		.ok()
		.and_then(|room_id| <&RoomId>::try_from(room_id).ok());

	match (room_id, short_of(value)) {
		| (Some(room_id), Some(handle)) => pointed_at(references, room_id.to_owned(), handle),
		| _ => damaged(references),
	}
}

fn event_row(references: References, _: &[u8], value: &[u8]) -> References {
	let handles = EventState::decode(value)
		.ok()
		.map(|row| once(row.before).chain(row.after));

	counted(references, handles)
}

fn memo(references: References, _: &[u8], value: &[u8]) -> References {
	counted(references, short_of(value).map(once))
}

fn connection(references: References, _: &[u8], value: &[u8]) -> References {
	let handles = deserialize_from_slice(value)
		.ok()
		.map(|Cbor(connection): Cbor<Connection>| {
			connection
				.rooms
				.into_values()
				.map(|room| room.shortstatehash)
				.filter(|handle| handle.ne(&0))
		});

	counted(references, handles)
}

// Each reference row that does not decode counts once.
fn counted(references: References, handles: Option<impl IntoIterator<Item = u64>>) -> References {
	match handles {
		| None => damaged(references),
		| Some(handles) => held(references, handles),
	}
}

fn pointed_at(
	references: References,
	room_id: OwnedRoomId,
	handle: ShortStateHash,
) -> References {
	let pointers = extended(references.pointers, once((room_id, handle)));

	held(References { pointers, ..references }, [handle])
}

fn damaged(references: References) -> References {
	References {
		damaged: references.damaged.saturating_add(1),
		..references
	}
}

// A handle of 0 names no snapshot; outside a sync connection, where it means
// none, the row naming it counts once as damaged.
fn held(references: References, handles: impl IntoIterator<Item = u64>) -> References {
	let (references, zero) = handles.into_iter().fold(
		(references, false),
		|(references, zero), handle| match handle {
			| 0 => (references, true),
			| handle => (holding(references, handle), zero),
		},
	);

	match zero {
		| false => references,
		| true => damaged(references),
	}
}

fn holding(mut references: References, handle: ShortStateHash) -> References {
	references.handles.insert(handle);
	references
}

/// Finds the room of a snapshot's root, memoising every layer the walk reads.
///
/// A walk stops at the first layer whose root the memo holds, so a layer shared
/// by several snapshots is read on the first walk through it alone. A missing
/// or malformed layer leaves the snapshot unplaced; a failed read is an error.
async fn place(
	services: &Services,
	legacy: &Legacy,
	create: Option<ShortStateKey>,
	placement: Placement,
	handle: ShortStateHash,
) -> Result<(Placement, Option<OwnedRoomId>)> {
	let roots = &placement.roots;
	let (root, read) =
		unfold((Some(handle), BTreeSet::new()), |climb| climbed(legacy, roots, climb))
			.ready_try_fold(Ended::default(), |ended, step| {
				Ok(step.break_value().unwrap_or(ended))
			})
			.await?;

	let roots = extended(placement.roots, read.into_iter().map(|layer| (layer, root)));
	let Some(root) = root else {
		return Ok((Placement { roots, ..placement }, None));
	};

	if let Some(room_id) = placement.rooms.get(&root).cloned() {
		return Ok((Placement { roots, ..placement }, room_id));
	}

	let room_id = root_room(services, legacy, create, root).await?;
	let rooms = extended(placement.rooms, once((root, room_id.clone())));

	Ok((Placement { roots, rooms }, room_id))
}

/// Takes one step of a walk toward a snapshot's root.
///
/// The walk ends at a root, at a layer whose root the memo holds, or at a layer
/// that is missing, does not decode, or repeats, which reaches no root. Its
/// last step carries the root, if any, and the handles it visited; a failed
/// read yields an error and ends the walk.
async fn climbed(
	legacy: &Legacy,
	roots: &Roots,
	(next, visited): Climb,
) -> Option<(Result<Step>, Climb)> {
	let handle = next?;
	let memo = roots.get(&handle).copied();
	let (visited, first) = match memo {
		| Some(_) => (visited, false),
		| None => first_visit(visited, handle),
	};

	// A walk on a serving database shares its worker between layers.
	consume_budget().await;

	let step = match (memo, first) {
		| (Some(root), _) => Ok(Break(root)),
		| (None, false) => Ok(Break(None)),
		| (None, true) => parent_of(legacy, handle).await,
	};

	let next = match step {
		| Err(error) => (Err(error), Climb::default()),
		| Ok(Break(root)) => (Ok(Break((root, visited))), Climb::default()),
		| Ok(Continue(parent)) => (Ok(Continue(())), (Some(parent), visited)),
	};

	Some(next)
}

async fn parent_of(legacy: &Legacy, handle: ShortStateHash) -> Result<Reached> {
	legacy
		.parent(handle)
		.map_ok(|parent| match parent {
			| Layer::Missing | Layer::Malformed => Break(None),
			| Layer::Found(None) => Break(Some(handle)),
			| Layer::Found(Some(parent)) => Continue(parent),
		})
		.await
}

/// Reads the room a root layer's create event names.
///
/// The lowest event under the create cell's short key is read, as the legacy
/// store's point read took it. A root without that entry, or whose event is
/// missing, does not decode or names no room, yields none; a failed read is an
/// error.
async fn root_room(
	services: &Services,
	legacy: &Legacy,
	create: Option<ShortStateKey>,
	root: ShortStateHash,
) -> Result<Option<OwnedRoomId>> {
	let Some(create) = create else {
		return Ok(None);
	};

	let Layer::Found(diff) = legacy.layer(root).await? else {
		return Ok(None);
	};

	let entries = compress_state_event(create, 0)..=compress_state_event(create, u64::MAX);
	let Some(&entry) = diff.added.range(entries).next() else {
		return Ok(None);
	};

	let (_, shorteventid) = parse_compressed_state_event(entry);

	services
		.timeline
		.get_checked_short(shorteventid)
		.map_ok(|found: Result<Located, Unread>| {
			found.ok().and_then(|Located { room_id }| room_id)
		})
		.await
}

fn filed(census: Census, handle: ShortStateHash, room_id: Option<OwnedRoomId>) -> Census {
	match room_id {
		| None => Census {
			unplaced: census.unplaced.saturating_add(1),
			..census
		},
		| Some(room_id) => placed(census, room_id, handle),
	}
}

// The handles ascend, so each placed handle is the highest yet.
fn placed(census: Census, room_id: OwnedRoomId, handle: ShortStateHash) -> Census {
	let rooms = filed_in(census.rooms, room_id, handle);

	Census { rooms, ceiling: handle, ..census }
}

fn filed_in(
	mut rooms: BTreeMap<OwnedRoomId, Room>,
	room_id: OwnedRoomId,
	handle: ShortStateHash,
) -> BTreeMap<OwnedRoomId, Room> {
	rooms
		.entry(room_id)
		.or_default()
		.handles
		.push(handle);

	rooms
}

/// Files each pointer under its room, marking the rooms that adopt a state.
///
/// The memo holds an entry per layer, so it is dropped before the pointers
/// fold.
fn with_pointers(placement: Placement, census: Census, pointers: Pointers) -> Census {
	let unclaimed = unclaimed(&placement, &pointers);
	let census = Census { layers: walked(&placement), ..census };

	drop(placement);

	pointers
		.into_iter()
		.fold(census, |census, (room_id, handle)| {
			pointed(census, room_id, handle, unclaimed.contains(&handle))
		})
}

/// Finds the pointers' snapshots no room claims: the root names no room, or one
/// without a pointer.
///
/// A snapshot whose walk reached no root does not read, so it is not among
/// them.
fn unclaimed(placement: &Placement, pointers: &Pointers) -> BTreeSet<ShortStateHash> {
	let claimed = |root| {
		placement
			.rooms
			.get(&root)
			.and_then(Option::as_ref)
			.is_some_and(|room_id| pointers.contains_key(room_id))
	};

	pointers
		.values()
		.copied()
		.filter(|handle| {
			placement
				.roots
				.get(handle)
				.copied()
				.flatten()
				.is_some_and(|root| claimed(root).is_false())
		})
		.collect()
}

// The memo only grows, so its length at the end is its peak.
fn walked(placement: &Placement) -> u64 {
	u64::try_from(placement.roots.len()).unwrap_or(u64::MAX)
}

fn pointed(
	mut census: Census,
	room_id: OwnedRoomId,
	handle: ShortStateHash,
	adopted: bool,
) -> Census {
	let room = census.rooms.entry(room_id).or_default();

	room.pointer = Some(handle);
	room.adopted = adopted;
	census
}

fn extended<C, T>(mut collection: C, items: impl IntoIterator<Item = T>) -> C
where
	C: Extend<T>,
{
	collection.extend(items);
	collection
}
