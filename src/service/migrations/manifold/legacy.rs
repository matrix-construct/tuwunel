//! Reads the legacy state store, compressed snapshots and their dictionaries,
//! through columns opened for the migration alone.
//!
//! A row that is missing or does not decode is told apart from a failed read,
//! which stays an error; an entry naming no cell is counted, never kept.

#[cfg(test)]
pub(crate) mod encode;
#[cfg(test)]
mod tests;

use std::{collections::BTreeSet, sync::Arc};

use futures::{TryFutureExt, TryStreamExt, stream::unfold};
use ruma::events::StateEventType;
use tokio::task::consume_budget;
use tuwunel_core::{
	Result, err, implement,
	itertools::Itertools,
	result::NotFound,
	utils::{IterStream, TryReadyExt, stream::WidebandExt},
};
use tuwunel_database::{Database, Handle, Map, deserialize_from_slice};
use tuwunel_matrix::TypeStateKey;

#[cfg(test)]
use crate::test_utils::Fault;
use crate::{
	Services,
	integrity::{
		ScanExt,
		short_ids::{
			short_of,
			state::{Diff, apply, decode},
		},
	},
	rooms::{
		manifold::key::encoded_cmp,
		short::{ShortEventId, ShortStateHash, ShortStateKey},
		state_compressor::{CompressedState, parse_compressed_state_event},
	},
};

pub(super) const STATEDIFF: &str = "shortstatehash_statediff";
pub(super) const STATEKEY: &str = "statekey_shortstatekey";
pub(super) const SHORTSTATEKEY: &str = "shortstatekey_statekey";

/// A snapshot's cells in stored order, each cell once.
///
/// Stored order is the manifold's key order, `type 0xFF state_key` bytewise,
/// which is neither the tuple's order nor string order.
pub type Cells = Vec<(TypeStateKey, ShortEventId)>;

// An entry of a full state: the cell its short key names, the key and the
// event.
type Named = (TypeStateKey, ShortStateKey, ShortEventId);

// The next layer to read and the layers read so far.
type Walk = (Option<ShortStateHash>, BTreeSet<ShortStateHash>);

// A layer read on a walk toward the root; `None` for one that does not read or
// repeats.
type Step = Result<Option<Diff>>;

type Parent = Layer<Option<ShortStateHash>>;

type Stored<'a> = Option<Handle<'a>>;

/// The legacy state store, read through columns opened for the migration alone.
///
/// The reverse dictionary is read whole when the store is opened; layers and
/// the forward dictionary are read as each snapshot asks.
pub struct Legacy {
	statediff: Arc<Map>,
	statekey: Arc<Map>,
	dictionary: Dictionary,

	/// Fails the layer and forward dictionary reads.
	#[cfg(test)]
	pub(crate) read: Fault,
}

/// One legacy snapshot as the builder takes it.
///
/// A snapshot whose state does not read examines no entries, so its `dropped`
/// is 0.
pub struct Snapshot {
	/// Its handle, which its version keeps as its position.
	pub handle: ShortStateHash,

	/// Its cells; `None` when one of its layers is missing, does not decode, or
	/// repeats.
	pub state: Option<Cells>,

	/// Entries left out: a second entry under one short key, an alias of a cell
	/// already held, or a short key the dictionary does not name.
	pub dropped: u64,
}

/// What a stored row holds, or why it holds nothing to read.
///
/// A failed read is no outcome here: it propagates through the enclosing
/// `Result`.
#[derive(Debug, Eq, PartialEq)]
pub(crate) enum Layer<T> {
	/// The row, decoded.
	Found(T),

	/// No row is stored.
	Missing,

	/// The row does not decode.
	Malformed,
}

/// Every cell the reverse dictionary names, read once into one buffer, found by
/// short key.
///
/// Each short key maps to the end of its cell's encoded name in `names`, the
/// previous entry's end being its start; keys are in ascending order.
#[derive(Default)]
struct Dictionary {
	names: Vec<u8>,
	ends: Vec<(ShortStateKey, usize)>,
}

/// Opens the legacy state columns and reads the reverse dictionary.
///
/// The columns are opened by name, never bound to a service, so the reader
/// lives only as long as the migration holds it.
///
/// # Errors
///
/// When a column is absent, or a read fails.
#[implement(Legacy)]
pub async fn open(services: &Services) -> Result<Self> {
	let db = &services.db;
	let names = column(db, SHORTSTATEKEY)?;

	Ok(Self {
		statediff: column(db, STATEDIFF)?,
		statekey: column(db, STATEKEY)?,
		dictionary: dictionary(services, &names).await?,
		#[cfg(test)]
		read: Fault::default(),
	})
}

/// Returns the bytes allocated for the reverse dictionary's two buffers.
///
/// Unused capacity counts, since the allocator holds it.
#[implement(Legacy)]
#[must_use]
pub fn dictionary_bytes(&self) -> usize {
	let Dictionary { names, ends } = &self.dictionary;
	let entry = size_of::<(ShortStateKey, usize)>();

	names
		.capacity()
		.saturating_add(ends.capacity().saturating_mul(entry))
}

/// Reads a snapshot's full state through its layers and files its entries by
/// cell.
///
/// The layers apply root first as the compressor applies them, each adding its
/// entries before removing; a root's removals are ignored.
///
/// # Errors
///
/// When a read fails; a layer that is missing or does not decode leaves no
/// state instead.
#[implement(Legacy)]
pub async fn full_state(&self, handle: ShortStateHash) -> Result<Snapshot> {
	let layers: Vec<_> = unfold((Some(handle), BTreeSet::new()), |walk| self.step(walk))
		.try_collect()
		.await?;

	let state = layers
		.into_iter()
		.rev()
		.try_fold(CompressedState::new(), |state, layer| layer.map(|diff| apply(state, diff)));

	let Some(state) = state else {
		return Ok(Snapshot { handle, state: None, dropped: 0 });
	};

	let (cells, dropped) = self.cells(state).await?;

	Ok(Snapshot { handle, state: Some(cells), dropped })
}

/// Reads the next layer toward the root.
///
/// A layer that is missing, does not decode or repeats yields `Ok(None)`, and
/// the walk ends after it. A root yields its layer before the walk ends, and a
/// failed read yields its error and ends the walk too.
#[implement(Legacy)]
async fn step(&self, (next, visited): Walk) -> Option<(Step, Walk)> {
	let handle = next?;
	let (visited, first) = first_visit(visited, handle);

	// A walk on a serving database shares its worker between layers.
	consume_budget().await;

	let layer = match first {
		| false => Ok(None),
		| true => self.layer(handle).map_ok(Layer::found).await,
	};

	let parent = layer
		.as_ref()
		.ok()
		.and_then(Option::as_ref)
		.and_then(|diff| diff.parent);

	Some((layer, (parent, visited)))
}

/// Files a full state's entries by cell, one entry per cell in stored order,
/// and counts the entries left out.
///
/// Of the entries under one short key the lowest event is kept, as today's
/// point read keeps it; an entry whose short key names no cell is left out. Of
/// the entries of several short keys naming one cell, the one under the key the
/// forward dictionary holds is kept, else the highest event.
#[implement(Legacy)]
async fn cells(&self, state: CompressedState) -> Result<(Cells, u64)> {
	let entries = state.len();
	let named = state
		.into_iter()
		.map(parse_compressed_state_event)
		.dedup_by(|(short, _), (next, _)| short == next)
		.filter_map(|(short, event)| {
			self.dictionary
				.cell(short)
				.map(|cell| (cell, short, event))
		})
		.sorted_unstable_by(|(cell, ..), (next, ..)| encoded_cmp(cell, next));

	// Equal cells compare equal in stored order, so one cell's entries are adjacent.
	let cells: Cells = named
		.as_slice()
		.chunk_by(|(cell, ..), (next, ..)| cell == next)
		.stream()
		.wide_then(|run| self.kept(run))
		.ready_try_filter_map(Ok)
		.try_collect()
		.await?;

	let dropped = entries.saturating_sub(cells.len()).try_into()?;

	Ok((cells, dropped))
}

/// Chooses the entry kept of those naming one cell.
///
/// A lone entry is kept. Of several, the one under the short key the forward
/// dictionary holds is kept; when that row is missing, does not decode, or
/// names none of them, the entry with the highest event is kept.
#[implement(Legacy)]
async fn kept(&self, run: &[Named]) -> Result<Option<(TypeStateKey, ShortEventId)>> {
	let forward = match run {
		| [] | [_] => None,
		| [(cell, ..), ..] =>
			self.shortstatekey(&cell.0, &cell.1)
				.map_ok(Layer::found)
				.await?,
	};

	// Each short key appears once in a run, so at most one entry matches.
	let kept = run
		.iter()
		.max_by_key(|&&(_, short, event)| (forward == Some(short), event))
		.map(|(cell, _, event)| (cell.clone(), *event));

	Ok(kept)
}

/// Reads a layer's parent and the entries it adds and removes.
///
/// A missing row is `Missing` and one that does not decode `Malformed`, while a
/// failed read is an error.
#[implement(Legacy)]
pub(crate) async fn layer(&self, handle: ShortStateHash) -> Result<Layer<Diff>> {
	self.stored(handle)
		.map_ok(|value| layered(value, decode))
		.await
}

/// Reads a layer's parent without decoding its entries; `Found(None)` for a
/// root.
///
/// The parent reads from the row's first 8 bytes alone, so a layer whose
/// entries do not decode still names its parent.
#[implement(Legacy)]
pub(crate) async fn parent(&self, handle: ShortStateHash) -> Result<Parent> {
	let parent = |value: &[u8]| {
		value
			.get(..8)
			.and_then(short_of)
			.map(|parent| parent.ne(&0).then_some(parent))
	};

	self.stored(handle)
		.map_ok(|value| layered(value, parent))
		.await
}

/// Reads the short key the forward dictionary holds for a cell.
///
/// An absent row is `Missing` and a stored value that is not 8 bytes
/// `Malformed`, while a failed read is an error.
#[implement(Legacy)]
pub(crate) async fn shortstatekey(
	&self,
	kind: &StateEventType,
	state_key: &str,
) -> Result<Layer<ShortStateKey>> {
	let value = self.statekey.qry(&(kind, state_key)).await;

	#[cfg(test)]
	let value = self.read.read(value);

	value
		.present()
		.map(|value| layered(value, short_of))
}

#[implement(Legacy)]
async fn stored(&self, handle: ShortStateHash) -> Result<Stored<'_>> {
	let value = self.statediff.get(&handle.to_be_bytes()).await;

	#[cfg(test)]
	let value = self.read.read(value);

	value.present()
}

/// Finds the cell a short key names, parsed as today's reader parses it.
///
/// A short key the dictionary does not hold, or whose name does not parse,
/// names no cell.
#[implement(Dictionary)]
fn cell(&self, short: ShortStateKey) -> Option<TypeStateKey> {
	let index = self
		.ends
		.binary_search_by_key(&short, |&(short, _)| short)
		.ok()?;

	let start = index
		.checked_sub(1)
		.and_then(|before| self.ends.get(before))
		.map_or(0, |&(_, end)| end);

	let &(_, end) = self.ends.get(index)?;

	self.names
		.get(start..end)
		.and_then(|name| deserialize_from_slice(name).ok())
}

/// Returns a walk's visited set with `handle` inserted.
///
/// The flag beside it is `true` on the first visit to that handle.
pub(super) fn first_visit(
	mut visited: BTreeSet<ShortStateHash>,
	handle: ShortStateHash,
) -> (BTreeSet<ShortStateHash>, bool) {
	let first = visited.insert(handle);

	(visited, first)
}

fn column(db: &Database, name: &str) -> Result<Arc<Map>> {
	db.open_cf(name)?
		.ok_or_else(|| err!(Database("The legacy state column {name} is missing.")))
}

async fn dictionary(services: &Services, names: &Arc<Map>) -> Result<Dictionary> {
	names
		.raw_scan()
		.scanned(&services.server)
		.ready_try_filter_map(|(key, name)| Ok(short_of(key).map(|short| (short, name))))
		.ready_try_fold(Dictionary::default(), |dictionary, (short, name)| {
			Ok(dictionary.push(short, name))
		})
		.await
}

#[implement(Dictionary)]
fn push(mut self, short: ShortStateKey, name: &[u8]) -> Self {
	self.names.extend_from_slice(name);
	self.ends.push((short, self.names.len()));
	self
}

fn layered<T>(value: Stored<'_>, decode: impl FnOnce(&[u8]) -> Option<T>) -> Layer<T> {
	value.map_or(Layer::Missing, |value| decode(&value).map_or(Layer::Malformed, Layer::Found))
}

impl<T> Layer<T> {
	fn found(self) -> Option<T> {
		match self {
			| Self::Missing | Self::Malformed => None,
			| Self::Found(found) => Some(found),
		}
	}
}
