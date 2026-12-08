//! Typed migration markers and the column that holds them.
//!
//! A namespaced marker is a row of `stepid_marker`: its key is the step's name
//! as raw UTF-8, the same bytes as the step's loose `global` key, and its value
//! is one class byte followed by the step's own payload. The one-byte value
//! `[1]` at the `global` key `marker_layout` selects this layout; without that
//! key the loose `global` keys are authoritative. A build that knows a marker
//! ignores its stored class; the class tells a build that does not know it how
//! to treat the database.

use std::{fmt, iter::once, ops::Deref, sync::Arc};

use tuwunel_core::{Err, Result, result::NotFound, warn};
use tuwunel_database::{Database, Handle, Map, Txn, keyval::ValBuf};

use super::{
	ADOPT_ACCOUNT_STATUS, ADOPT_EMAIL_BINDINGS, CLEAR_SERVERNAME_STATUS,
	CLEAR_STATE_LOCAL_ERROR_MEMOS, FIX_BAD_DOUBLE_SEPARATOR, FIX_HASHED_SENTINEL_PASSWORDS,
	FIX_PDU_MISSING_ROOM_ID, FIX_READRECEIPT_DUPLICATES, FIX_REFERENCEDEVENTS_SEP,
	FIX_ROOMUSERID_JOINED, IMPORTED_CONDUIT_KNOCKS, MIGRATE_PROFILE_KEYS,
	REBUILD_LIVE_THREAD_ACTIVITY, REBUILD_RELATESTO_TYPED, REBUILD_ROOMID_TSCOUNT_PDUCOUNT,
	REBUILD_THREAD_ACTIVITY, REBUILD_THREAD_SUMMARIES, REMOVE_REMOTE_MEDIA_USERID, SHA256_MEDIA,
	SPLIT_CONDUIT_HIGHLIGHT, UPGRADE_LEGACY_MEDIAID_USER, injectivity, redactions, token_expiry,
};

#[cfg(test)]
mod tests;

/// How a build that does not know a marker treats the database carrying it.
///
/// A build that knows the marker ignores its stored class.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Class {
	/// An unknown marker of this class lets every boot proceed.
	///
	/// When `reap` is set, a writable boot deletes the marker, so the release
	/// that wrote it runs its step again.
	Compatible {
		reap: bool,
	},

	/// A read-only or secondary open proceeds; a writable boot refuses.
	ReadOnly,

	/// Every boot refuses.
	Incompatible,
}

/// The class of a marker any older build may ignore and leave in place.
///
/// A writable boot keeps the stamp, so returning to the release that wrote it
/// does not run the step again on account of the downgrade.
pub(crate) const COMPATIBLE: Class = Class::Compatible { reap: false };

/// A migration step's name and how a build that does not know it treats it.
///
/// The class is fixed when the marker is first stamped; a change of meaning
/// takes a new name.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Marker {
	pub(crate) name: &'static str,
	pub(crate) class: Class,
}

/// Each database keeps tuwunel's migration markers in one of these storages.
///
/// Without the `global` key `marker_layout` the loose keys are authoritative;
/// that key holding `[1]` selects the namespace.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Storage {
	/// Loose keys in `global`, each holding only the step's payload.
	Loose,

	/// Rows of `stepid_marker`, each carrying its class before the payload.
	Namespace,
}

/// Exposes a stored marker's payload, without a namespaced row's class byte.
///
/// It keeps the read's pinned value, so the payload is never copied; the
/// offset never exceeds the value's length.
pub(crate) struct Payload<'a> {
	handle: Handle<'a>,
	offset: usize,
}

const COLUMN: &str = "stepid_marker";

const LAYOUT: &[u8] = b"marker_layout";

const LAYOUT_VERSION: u8 = 1;

/// Every marker this build knows.
///
/// Append-only: a name whose class is not compatible never leaves it, since a
/// build that forgot it would refuse its own database, and a retired step keeps
/// its name.
pub(crate) static REGISTRY: &[&Marker] = &[
	SHA256_MEDIA,
	FIX_PDU_MISSING_ROOM_ID,
	FIX_BAD_DOUBLE_SEPARATOR,
	FIX_ROOMUSERID_JOINED,
	FIX_REFERENCEDEVENTS_SEP,
	FIX_READRECEIPT_DUPLICATES,
	FIX_HASHED_SENTINEL_PASSWORDS,
	UPGRADE_LEGACY_MEDIAID_USER,
	REMOVE_REMOTE_MEDIA_USERID,
	REBUILD_ROOMID_TSCOUNT_PDUCOUNT,
	REBUILD_RELATESTO_TYPED,
	MIGRATE_PROFILE_KEYS,
	REBUILD_THREAD_SUMMARIES,
	CLEAR_SERVERNAME_STATUS,
	CLEAR_STATE_LOCAL_ERROR_MEMOS,
	ADOPT_ACCOUNT_STATUS,
	ADOPT_EMAIL_BINDINGS,
	token_expiry::RESTORE,
	token_expiry::ADOPT,
	redactions::MARKER,
	REBUILD_LIVE_THREAD_ACTIVITY,
	SPLIT_CONDUIT_HIGHLIGHT,
	IMPORTED_CONDUIT_KNOCKS,
	REBUILD_THREAD_ACTIVITY,
	injectivity::MARKER,
	injectivity::SUPERSEDED,
	injectivity::CACHE_CLEARED,
];

/// Reports whether a migration step has stamped its marker.
///
/// Only the storage the database's layout names is read, so a loose key left
/// beside namespaced markers reads as absent. Only a missing record is
/// absence; any other read error propagates.
pub(crate) async fn present(db: &Database, marker: &Marker) -> Result<bool> {
	let storage = storage(db).await?;

	map(db, storage)
		.get(marker.name)
		.await
		.present()
		.map(|stamp| stamp.is_some())
}

/// Reads the payload a migration step stored with its marker.
///
/// Only the storage the database's layout names is read, as for [`present`],
/// and a namespaced record's class byte is stripped.
///
/// # Errors
///
/// A namespaced record without its class byte, which only damage leaves, and
/// any failed read other than a missing record.
pub(crate) async fn get<'a>(db: &'a Database, marker: &Marker) -> Result<Option<Payload<'a>>> {
	let storage = storage(db).await?;

	map(db, storage)
		.get(marker.name)
		.await
		.present()?
		.map(|handle| match storage {
			| Storage::Loose => Ok(Payload { handle, offset: 0 }),
			| Storage::Namespace if handle.is_empty() =>
				Err!(Database("Migration marker {marker} has no class byte")),
			| Storage::Namespace => Ok(Payload { handle, offset: 1 }),
		})
		.transpose()
}

/// Records that a migration step has run, in the storage the database's layout
/// names.
///
/// A namespaced stamp carries the marker's class byte. The write flushes unless
/// the WAL is corked, as any single map write does.
///
/// # Panics
///
/// Panics when the marker is not registered, or is registered with another
/// class: the next boot would read the stamp as another build's and could
/// refuse the database.
pub(crate) async fn stamp(db: &Database, marker: &Marker) -> Result {
	assert_registered(marker);

	let storage = storage(db).await?;
	let class = storage
		.eq(&Storage::Namespace)
		.then_some(u8::from(marker.class));

	map(db, storage).insert(marker.name, class.as_slice());

	Ok(())
}

/// Queues a migration step's marker with its payload in a transaction.
///
/// The record goes to the storage given, read once by a caller that stages
/// several; a namespaced record carries the marker's class byte before the
/// payload. Nothing is written until the transaction executes.
///
/// # Panics
///
/// Panics when the marker is not registered, or is registered with another
/// class, as [`stamp`] does.
pub(crate) fn stage(
	db: &Database,
	txn: Txn,
	storage: Storage,
	marker: &Marker,
	payload: &[u8],
) -> Txn {
	assert_registered(marker);

	let column = map(db, storage);

	match storage {
		| Storage::Loose => staged(txn, column, marker.name, payload),
		| Storage::Namespace => staged(txn, column, marker.name, classed(marker, payload)),
	}
}

/// Reads which storage this database keeps tuwunel's migration markers in.
///
/// Without the `marker_layout` key the loose `global` keys are authoritative;
/// with the one value this build knows, the namespace is.
///
/// # Errors
///
/// A layout value this build does not know, which only a newer build writes,
/// and any failed read.
pub(crate) async fn storage(db: &Database) -> Result<Storage> {
	let layout = db["global"].get(LAYOUT).await.present()?;

	match layout.as_deref() {
		| None => Ok(Storage::Loose),
		| Some([LAYOUT_VERSION]) => Ok(Storage::Namespace),
		| Some(layout) => Err!(Database(
			"Database marker layout {layout:?} is not the one this build reads \
			 ({LAYOUT_VERSION}). A newer tuwunel wrote it; run that release or a later one."
		)),
	}
}

/// Deletes a marker from both storages, so its step runs again.
///
/// # Errors
///
/// As [`remove_each`].
pub(crate) fn remove(db: &Database, marker: &Marker) -> Result { remove_each(db, [marker]) }

/// Deletes markers from both storages, so their steps run again.
///
/// One atomic write deletes every supplied marker from both columns, without
/// reading which storage is authoritative.
///
/// # Errors
///
/// A write the engine rejects, or a failed sync of the WAL after it; the sync
/// runs even while the WAL is corked.
pub(crate) fn remove_each<'a, Markers>(db: &Database, markers: Markers) -> Result
where
	Markers: IntoIterator<Item = &'a Marker>,
{
	let maps = [&db["global"], &db[COLUMN]];

	markers
		.into_iter()
		.flat_map(|marker| maps.map(|map| (map, marker.name)))
		.fold(db.txn(), |mut txn, (map, name)| {
			txn.del_raw(map, name);
			txn
		})
		.try_execute()
		.map_err(Into::into)
}

/// Reports whether a key another server writes into `global` is present.
///
/// Such keys (`unembed_unsigned_info`, a sibling's lineage marker) never move
/// into the namespace, so this always reads `global`. Only a missing record is
/// absence; any other read error is logged and propagates.
pub(crate) async fn foreign_present(db: &Database, name: &[u8]) -> Result<bool> {
	db["global"]
		.get(name)
		.await
		.present()
		.map(|value| value.is_some())
		.inspect_err(|error| {
			let name = String::from_utf8_lossy(name);

			warn!(%name, %error, "Foreign database key failed to read");
		})
}

impl Marker {
	#[must_use]
	pub(crate) const fn new(name: &'static str, class: Class) -> Self { Self { name, class } }
}

impl fmt::Display for Marker {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str(self.name) }
}

impl From<Class> for u8 {
	fn from(class: Class) -> Self {
		match class {
			| Class::Compatible { reap: false } => 1,
			| Class::Compatible { reap: true } => 2,
			| Class::ReadOnly => 3,
			| Class::Incompatible => 4,
		}
	}
}

impl TryFrom<u8> for Class {
	type Error = u8;

	fn try_from(code: u8) -> Result<Self, Self::Error> {
		match code {
			| 1 => Ok(COMPATIBLE),
			| 2 => Ok(Self::Compatible { reap: true }),
			| 3 => Ok(Self::ReadOnly),
			| 4 => Ok(Self::Incompatible),
			| unknown => Err(unknown),
		}
	}
}

impl Deref for Payload<'_> {
	type Target = [u8];

	#[inline]
	fn deref(&self) -> &Self::Target { &self.handle[self.offset..] }
}

/// Exposes the marker's name as the raw key its loose stamp is written under.
///
/// It lets a test plant or clear a loose stamp under a typed marker directly.
impl AsRef<[u8]> for Marker {
	#[inline]
	fn as_ref(&self) -> &[u8] { self.name.as_bytes() }
}

fn map(db: &Database, storage: Storage) -> &Arc<Map> {
	match storage {
		| Storage::Loose => &db["global"],
		| Storage::Namespace => &db[COLUMN],
	}
}

fn assert_registered(marker: &Marker) {
	assert_eq!(
		registered(marker.name.as_bytes()),
		Some(marker),
		"migration marker {marker} is not registered with class {:?}",
		marker.class,
	);
}

fn registered(name: &[u8]) -> Option<&'static Marker> {
	REGISTRY
		.iter()
		.copied()
		.find(|known| known.name.as_bytes() == name)
}

fn staged<Value>(mut txn: Txn, map: &Map, key: &str, value: Value) -> Txn
where
	Value: AsRef<[u8]>,
{
	txn.insert_raw(map, key, value);
	txn
}

fn classed(marker: &Marker, payload: &[u8]) -> ValBuf {
	once(u8::from(marker.class))
		.chain(payload.iter().copied())
		.collect()
}
