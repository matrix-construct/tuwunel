//! A write stages its chain versions in order under the room's state lock,
//! after re-reading the pointer they were prepared against.
//!
//! Each version takes its position as it is staged, so a room's positions rise
//! in the order its writes commit.

#[cfg(test)]
mod tests;

use std::{iter::once, sync::Arc};
#[cfg(test)]
use std::{num::NonZeroU64, sync::atomic::Ordering::Relaxed};

use futures::{StreamExt, TryStreamExt};
use ruma::RoomId;
use tuwunel_core::{
	Err, Result, debug_warn, error, implement,
	result::NotFound,
	smallvec::{SmallVec, smallvec},
	utils::{
		BoolExt, split_first,
		stream::{IterStream, TryReadyExt},
	},
};
use tuwunel_database::{Interfix, Map, Qry, Txn, deserialize_key};

use super::{
	chain::{Chained, Parent, Prepared},
	rows::{current_rows, removed, version_rows},
};
use crate::{
	globals::Permit,
	rooms::{
		manifold::{
			At, Service,
			key::{IndexKey, MainKey, Position, RoomPrefix, SideKey, key_buf},
			meta::{Meta, TailKey},
		},
		short::ShortStateHash,
		state::RoomMutexGuard,
	},
};

/// The chain versions a write staged: their handles, and the oldest one's
/// count.
///
/// The caller holds the count until its write commits, so a reader that
/// follows the retired frontier cannot pass the versions before they are
/// visible.
pub struct Staged {
	/// The versions' handles.
	pub handles: Handles,

	/// The oldest version's count.
	pub count: Permit,
}

/// The handles one write stages: one, or two for a join.
///
/// They are oldest first; the last is the room's new state.
pub type Handles = SmallVec<[ShortStateHash; 2]>;

/// What a room's first write clears, gathered as its prefixes are scanned.
///
/// A group is recorded as its contiguous run of side keys begins.
struct Cleared {
	txn: Txn,
	positions: Vec<u64>,
	groups: Vec<u64>,
	deleted: usize,
}

/// A scanned row's version, and its group when it is a side row.
type Place = (u64, Option<u64>);

/// Stages a prepared state into the caller's write: its version with the room's
/// pointer, or nothing when the room keeps its state.
///
/// Returns the handle of the room's state once the write commits, and a new
/// version's count, which the caller holds until then.
///
/// # Errors
///
/// As [`Self::stage_chain`], for a new version.
///
/// # Panics
///
/// The prepared state has neither a version nor a tail.
#[implement(Service)]
pub async fn stage_prepared(
	&self,
	txn: Txn,
	room_id: &RoomId,
	Prepared { tail, version }: Prepared,
	state_lock: &RoomMutexGuard,
) -> Result<(Txn, ShortStateHash, Option<Permit>)> {
	let Some(version) = version else {
		let tail = tail.expect("a state with no version is the room's own");

		return Ok((txn, tail, None));
	};

	let (txn, staged) = self
		.stage_chain(txn, room_id, once(version), state_lock)
		.await?;

	Ok((txn, staged.newest(), Some(staged.count)))
}

/// Stages chain versions and the room's pointer into the caller's write.
///
/// The caller holds the state lock of `room_id` and supplies versions prepared
/// for that room. The pointer is read again first: the first version's parent
/// must be the room's current state, and each later version's the one staged
/// before it. Each version then takes a fresh position, which must rise above its
/// predecessor's.
///
/// The room's current state moves with the pointer. Each version sets or deletes
/// the cells it changes there, and the version row names the last one staged.
///
/// An error drops the whole write passed in, with any rows the caller staged in it
/// before the call.
///
/// # Errors
///
/// A failed read of the pointer or of the rows a room without state still
/// holds, a version prepared against another parent, or a position that does
/// not rise.
///
/// # Panics
///
/// The versions are empty.
#[implement(Service)]
pub async fn stage_chain<Versions>(
	&self,
	txn: Txn,
	room_id: &RoomId,
	versions: Versions,
	state_lock: &RoomMutexGuard,
) -> Result<(Txn, Staged)>
where
	Versions: IntoIterator<Item = Chained, IntoIter: Send> + Send,
{
	let (first, rest) =
		split_first(versions.into_iter()).expect("a stage holds at least one version");

	let pointer = self.pointer(room_id).await?;

	expect_parent(room_id, &first, pointer.into())?;

	let (txn, deleted) = match pointer {
		| Some(_) => (txn, 0),
		| None => self.stage_room_clear(txn, room_id).await?,
	};

	if deleted > 0 {
		debug_warn!(%room_id, deleted, "Cleared rows a room kept without state.");
	}

	let (txn, position, count) = self.stage_version(txn, room_id, &first, pointer)?;
	let (txn, handles) = self.stage_rest(room_id, (txn, smallvec![position]), rest)?;

	let staged = Staged { handles, count };
	let txn = self
		.services
		.state
		.stage_room_state(txn, room_id, staged.newest(), state_lock);

	Ok((txn, staged))
}

impl Staged {
	/// Returns the newest version's handle.
	///
	/// It names the room's state once the write commits.
	///
	/// # Panics
	///
	/// No version is staged, which [`Service::stage_chain`] never answers.
	#[must_use]
	pub fn newest(&self) -> ShortStateHash {
		self.handles
			.last()
			.copied()
			.expect("a stage holds at least one version")
	}
}

#[implement(Service)]
fn stage_rest<Rest>(
	&self,
	room_id: &RoomId,
	staged: (Txn, Handles),
	mut rest: Rest,
) -> Result<(Txn, Handles)>
where
	Rest: Iterator<Item = Chained>,
{
	rest.try_fold(staged, |staged, version| self.stage_later(room_id, staged, &version))
}

#[implement(Service)]
fn stage_later(
	&self,
	room_id: &RoomId,
	(txn, handles): (Txn, Handles),
	version: &Chained,
) -> Result<(Txn, Handles)> {
	expect_parent(room_id, version, Parent::Staged)?;

	let floor = handles.last().copied();
	let (txn, position, _) = self.stage_version(txn, room_id, version, floor)?;

	Ok((txn, pushed(handles, position)))
}

/// Draws a version's position, checks that it rises above `floor`, and stages
/// the version's rows and the room's current state at it.
///
/// Both go in the caller's write, so the current state never names a version
/// whose rows are not there.
#[implement(Service)]
fn stage_version(
	&self,
	txn: Txn,
	room_id: &RoomId,
	version: &Chained,
	floor: Option<u64>,
) -> Result<(Txn, u64, Permit)> {
	let (position, count) = self.draw();

	if floor.is_some_and(|floor| position <= floor) {
		error!(%room_id, position, ?floor, "A drawn state position does not rise above its parent.");

		let message = "a drawn state position does not rise above its parent";
		let room_id = room_id.to_owned();

		return Err!(InconsistentRoomState(message, room_id));
	}

	let rows = version_rows(room_id, At::Chain(position), &version.changes);
	let txn = self.stage_rows(txn, rows);

	let cells = version
		.changes
		.iter()
		.map(|(cell, event)| (cell, *event));

	let txn = self.stage_currents(txn, current_rows(room_id, position, cells));

	Ok((txn, position, count))
}

#[implement(Service)]
fn draw(&self) -> (u64, Permit) {
	let count = self.services.globals.next_count();
	let position = *count;

	#[cfg(test)]
	let position =
		NonZeroU64::new(self.next_position.swap(0, Relaxed)).map_or(position, NonZeroU64::get);

	(position, count)
}

/// Stages the deletes of every manifold row a room holds.
///
/// They are its main, side and index keys, its current state, the meta rows of the
/// versions those name and the tail rows of the groups. Returned beside the write
/// is how many keys the room held. A key may be damaged and name another room's
/// version: the key is deleted, and a version whose meta row does not name this
/// room stays.
///
/// # Errors
///
/// A failed read, or a main, side or index key that does not decode. The write
/// passed in is dropped, with any rows the caller staged in it before the call.
#[implement(Service)]
pub async fn stage_room_clear(&self, txn: Txn, room_id: &RoomId) -> Result<(Txn, usize)> {
	let db = &self.db;
	let (main, side, index) = (
		&db.roomcellposition_shorteventid,
		&db.roomgroupcellposition_shorteventid,
		&db.roomposition_changedcells,
	);

	let prefix = key_buf::<RoomPrefix<'_>>((room_id, Interfix));
	let cleared = Cleared {
		txn,
		positions: Vec::new(),
		groups: Vec::new(),
		deleted: 0,
	};

	let cleared = scanned(cleared, main, &prefix, main_place).await?;
	let cleared = scanned(cleared, side, &prefix, side_place).await?;
	let cleared = scanned(cleared, index, &prefix, index_place).await?;

	let Cleared { txn, positions, groups, deleted } = cleared;
	let (txn, current) = self.stage_current_clear(txn, room_id).await?;
	let handles = distinct(positions, &groups);
	let foreign = self.not_owned(room_id, &handles).await?;

	if foreign.is_empty().is_false() {
		debug_warn!(%room_id, ?foreign, "Kept versions a room's keys name that are not its own.");
	}

	let is_own = |handle: &u64| foreign.binary_search(handle).is_err();
	let metas = handles.into_iter().filter(is_own).map(key_buf);
	let tails = groups
		.into_iter()
		.filter(is_own)
		.map(|group| key_buf::<TailKey>((group, Interfix)));

	let meta = &db.shortstatehash_statemeta;
	let txn = metas
		.chain(tails)
		.fold(txn, |txn, key| removed(txn, meta, key));

	Ok((txn, deleted.saturating_add(current)))
}

/// Finds which of `handles` have a meta row that does not name the room, in the
/// order given.
///
/// A row that does not decode names no room, so its handle is one of them. A
/// handle without a row is not, as it names no version of any room.
#[implement(Service)]
async fn not_owned(
	&self,
	room_id: &RoomId,
	handles: &[ShortStateHash],
) -> Result<Vec<ShortStateHash>> {
	let versions = || handles.iter().copied().stream();

	versions()
		.qry(&self.db.shortstatehash_statemeta)
		.zip(versions())
		.map(|(meta, handle)| {
			#[cfg(test)]
			let meta = self.meta_read.read(meta);

			meta.present().map(|meta| (meta, handle))
		})
		.ready_try_filter_map(|(meta, handle)| {
			let foreign = meta
				.as_deref()
				.map(Meta::decode)
				.is_some_and(|meta| !meta.is_ok_and(|meta| meta.room_id == room_id))
				.then_some(handle);

			Ok(foreign)
		})
		.try_collect()
		.await
}

async fn scanned<Placed>(
	cleared: Cleared,
	map: &Arc<Map>,
	prefix: &[u8],
	place: Placed,
) -> Result<Cleared>
where
	Placed: Fn(&[u8]) -> Result<Place> + Send + Sync,
{
	map.raw_keys_prefix(prefix)
		.ready_try_fold(cleared, |cleared, key| {
			let (position, group) = place(key)?;

			Ok(cleared.row(map, key, position, group))
		})
		.await
}

/// Merges the positions and the groups a room's keys name, each once, in order.
fn distinct(mut positions: Vec<u64>, groups: &[u64]) -> Vec<u64> {
	positions.extend_from_slice(groups);
	positions.sort_unstable();
	positions.dedup();
	positions
}

fn main_place(key: &[u8]) -> Result<Place> {
	deserialize_key(key).map(|(.., Position(position)): MainKey<'_>| (position, None))
}

fn side_place(key: &[u8]) -> Result<Place> {
	deserialize_key(key)
		.map(|(_, group, .., Position(position)): SideKey<'_>| (position, Some(group)))
}

fn index_place(key: &[u8]) -> Result<Place> {
	deserialize_key(key).map(|(_, Position(position)): IndexKey<'_>| (position, None))
}

#[implement(Cleared)]
fn row(mut self, map: &Map, key: &[u8], position: u64, group: Option<u64>) -> Self {
	let group = group.filter(|group| self.groups.last() != Some(group));

	self.txn.del_raw(map, key);
	self.positions.push(position);
	self.groups.extend(group);
	self.deleted = self.deleted.saturating_add(1);
	self
}

fn expect_parent(room_id: &RoomId, version: &Chained, expected: Parent) -> Result {
	if version.parent == expected {
		return Ok(());
	}

	error!(
		%room_id,
		parent = ?version.parent,
		?expected,
		"A prepared state's parent is not the room's current state."
	);

	let message = "a prepared state's parent is not the room's current state";
	let room_id = room_id.to_owned();

	Err!(InconsistentRoomState(message, room_id))
}

fn pushed(mut handles: Handles, handle: ShortStateHash) -> Handles {
	handles.push(handle);
	handles
}
