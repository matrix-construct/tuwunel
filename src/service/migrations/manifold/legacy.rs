//! Reads the legacy state store, compressed snapshots and their dictionaries,
//! through columns opened for the migration alone.
//!
//! A row that is missing or does not decode is told apart from a failed read,
//! which stays an error.

#[cfg(test)]
pub(crate) mod encode;
#[cfg(test)]
mod tests;

use std::sync::Arc;

use futures::TryFutureExt;
use ruma::events::StateEventType;
use tuwunel_core::{Result, err, implement, result::NotFound, utils::TryReadyExt};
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
			state::{Diff, decode},
		},
	},
	rooms::short::{ShortStateHash, ShortStateKey},
};

const STATEDIFF: &str = "shortstatehash_statediff";
const STATEKEY: &str = "statekey_shortstatekey";
const SHORTSTATEKEY: &str = "shortstatekey_statekey";

type Parent = Layer<Option<ShortStateHash>>;

type Stored<'a> = Option<Handle<'a>>;

/// The legacy state store, read through columns opened for the migration alone.
///
/// The reverse dictionary is read whole when the store is opened; layers and
/// the forward dictionary are read as each snapshot asks.
pub struct Legacy {
	statediff: Arc<Map>,
	statekey: Arc<Map>,
	#[cfg_attr(
		not(test),
		expect(
			dead_code,
			reason = "Only tests read this until the snapshot walk does."
		)
	)]
	dictionary: Dictionary,

	/// Fails the layer and forward dictionary reads.
	#[cfg(test)]
	pub(crate) read: Fault,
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

/// Reads a layer's parent and the entries it adds and removes.
///
/// A missing row is `Missing` and one that does not decode `Malformed`, while a
/// failed read is an error.
#[implement(Legacy)]
#[cfg_attr(
	not(test),
	expect(
		dead_code,
		reason = "Only tests read this until the snapshot walk does."
	)
)]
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
#[cfg_attr(
	not(test),
	expect(
		dead_code,
		reason = "Only tests read this until the census does."
	)
)]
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
#[cfg_attr(
	not(test),
	expect(
		dead_code,
		reason = "Only tests read this until the snapshot walk does."
	)
)]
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
#[cfg_attr(
	not(test),
	expect(
		dead_code,
		reason = "Only tests read this until the snapshot walk does."
	)
)]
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
