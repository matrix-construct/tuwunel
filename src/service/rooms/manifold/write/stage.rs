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

use ruma::RoomId;
use tuwunel_core::{
	Err, Result, debug_warn, error, implement,
	itertools::Itertools,
	smallvec::{SmallVec, smallvec},
	utils::{split_first, stream::TryReadyExt},
};
use tuwunel_database::{Interfix, Map, Txn, deserialize_key};

use super::{
	chain::{Chained, Parent, Prepared},
	rows::version_rows,
};
use crate::{
	globals::Permit,
	rooms::{
		manifold::{
			At, Service,
			key::{IndexKey, MainKey, Position, RoomPrefix, SideKey, key_buf},
			meta::TailKey,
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
/// before it.
/// Each version then takes a fresh position, which must rise above its
/// predecessor's. An error drops the whole write passed in, with any rows the
/// caller staged in it before the call.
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

	let txn = match pointer {
		| Some(_) => txn,
		| None => self.stage_cleanup(txn, room_id).await?,
	};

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
/// the version's rows.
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

	Ok((self.stage_rows(txn, rows), position, count))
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

/// Stages the deletes of every row a room without state still holds, ahead of
/// its first version.
///
/// The main, side and index maps are scanned under the room's prefix; each key
/// is deleted, and so are the meta rows of the versions they name and the tail
/// rows of the groups. The deletes commit with the room's first version.
#[implement(Service)]
async fn stage_cleanup(&self, txn: Txn, room_id: &RoomId) -> Result<Txn> {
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
	let metas = positions
		.into_iter()
		.sorted_unstable()
		.dedup()
		.map(key_buf);

	let tails = groups
		.into_iter()
		.map(|group| key_buf::<TailKey>((group, Interfix)));

	let meta = &db.shortstatehash_statemeta;
	let txn = metas
		.chain(tails)
		.fold(txn, |txn, key| removed(txn, meta, key));

	if deleted > 0 {
		debug_warn!(%room_id, deleted, "Cleared rows a room kept without state.");
	}

	Ok(txn)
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

fn removed(mut txn: Txn, map: &Map, key: impl AsRef<[u8]>) -> Txn {
	txn.del_raw(map, key);
	txn
}
