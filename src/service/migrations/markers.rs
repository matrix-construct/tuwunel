//! Typed migration markers and the column that holds them.
//!
//! A namespaced marker is a row of `stepid_marker`: its key is the step's name
//! as raw UTF-8, the same bytes as the step's loose `global` key, and its value
//! is one class byte followed by the step's own payload. The one-byte value
//! `[1]` at the `global` key `marker_layout` selects this layout; without that
//! key the loose `global` keys are authoritative. A build that knows a marker
//! ignores its stored class; the class tells a build that does not know it how
//! to treat the database.

use std::{
	borrow::Cow,
	fmt::{self, Write},
	iter::once,
	ops::Deref,
	sync::Arc,
};

use futures::{Stream, TryStreamExt, stream::once as once_stream};
use tuwunel_core::{
	Err, Result, debug_warn, implement,
	result::NotFound,
	utils::{BoolExt, IterStream, TryReadyExt},
	warn,
};
use tuwunel_database::{Database, Handle, Map, Txn, keyval::ValBuf};

#[cfg(test)]
use super::manifold;
use super::{
	ADOPT_ACCOUNT_STATUS, ADOPT_EMAIL_BINDINGS, ADOPT_MODERATION, CLEAR_SERVERNAME_STATUS,
	CLEAR_STATE_LOCAL_ERROR_MEMOS, FIX_BAD_DOUBLE_SEPARATOR, FIX_HASHED_SENTINEL_PASSWORDS,
	FIX_PDU_MISSING_ROOM_ID, FIX_READRECEIPT_DUPLICATES, FIX_REFERENCEDEVENTS_SEP,
	FIX_ROOMUSERID_JOINED, IMPORTED_CONDUIT_KNOCKS, MARKERS, MIGRATE_PROFILE_KEYS,
	REBUILD_LIVE_THREAD_ACTIVITY, REBUILD_RELATESTO_TYPED, REBUILD_ROOMID_TSCOUNT_PDUCOUNT,
	REBUILD_THREAD_ACTIVITY, REBUILD_THREAD_SUMMARIES, REMOVE_REMOTE_MEDIA_USERID,
	SEED_PUSHKEYSENDER_PUSHER, SHA256_MEDIA, SPLIT_CONDUIT_HIGHLIGHT,
	UPGRADE_LEGACY_MEDIAID_USER, import_conduit_profiles, injectivity, prev_content, redactions,
	rekey_threaded_receipts, remove_backfilled_private_reads, token_expiry,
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

/// Collects what the marker check decides for each marker this build does not
/// know.
///
/// A refusal drops every staged deletion, those of markers met earlier in the
/// scan included, so a refused database is left as it was.
#[derive(Default)]
struct Unknowns {
	/// Lists each refused marker with its class, comma-separated.
	refused: String,

	/// Records that a refused marker also refuses a read-only open.
	refuses_read_only: bool,

	/// Deletes the reaped markers, staged on the first and executed only when
	/// nothing is refused.
	deletes: Option<Txn>,

	reaped: String,
	ignored: String,
}

type UnknownMarker<'a> = (&'a [u8], Option<Class>);

const COLUMN: &str = "stepid_marker";

const LAYOUT: &[u8] = b"marker_layout";

const LAYOUT_VERSION: u8 = 1;

const UNREADABLE: &str = "unreadable class";

const EMPTY_NAME: &str = "\"\"";

const READ_ONLY_HINT: &str = " A read-only open (rocksdb.read_only) is allowed.";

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
	ADOPT_MODERATION,
	rekey_threaded_receipts::MARKER,
	remove_backfilled_private_reads::MARKER,
	prev_content::MARKER,
	import_conduit_profiles::MARKER,
	SEED_PUSHKEYSENDER_PUSHER,
	// Test builds only: a release that knew it would boot a migrated store it cannot read.
	#[cfg(test)]
	manifold::MARKER,
];

/// Lists every marker a build without the namespace stamps as a loose `global`
/// key.
///
/// The translation moves each one present into the namespace. The table freezes
/// once a release writes the namespace: a marker added after it is stamped
/// only after the translation has run, so it is never written loose. Every
/// entry is compatible and never reaped, which stays harmless should a later
/// build forget a name.
pub(crate) static LOOSE: [&Marker; 33] = [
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
	injectivity::MARKER,
	injectivity::SUPERSEDED,
	injectivity::CACHE_CLEARED,
	REBUILD_THREAD_ACTIVITY,
	ADOPT_MODERATION,
	rekey_threaded_receipts::MARKER,
	remove_backfilled_private_reads::MARKER,
	prev_content::MARKER,
	import_conduit_profiles::MARKER,
	SEED_PUSHKEYSENDER_PUSHER,
];

/// Refuses a database carrying namespaced markers this build does not know,
/// unless their classes let this boot proceed.
///
/// An incompatible or undecodable marker refuses every open, and a read-only
/// compatible one a writable open. A compatible marker is ignored; a reaped one
/// is deleted on a writable open, so the release that wrote it runs its step
/// again, but only when nothing is refused. A store without the
/// `marker_layout` switch has no namespace and passes after that one read.
///
/// # Errors
///
/// A refusal naming each refused marker and its class, an unknown marker
/// layout, a failed read, or a rejected delete.
pub(crate) async fn check_unknown(db: &Database) -> Result {
	let writable = !db.is_read_only();
	let Unknowns {
		refused,
		refuses_read_only,
		deletes,
		reaped,
		ignored,
	} = unknown(db)
		.ready_try_fold(Unknowns::default(), |unknowns, (name, class)| {
			Ok(unknowns.add(db, name, class, writable))
		})
		.await?;

	if !refused.is_empty() {
		let hint = refuses_read_only
			.is_false()
			.then_some(READ_ONLY_HINT)
			.unwrap_or_default();

		return Err!(Database(
			"Database carries migrations this build does not know: {refused}. A newer tuwunel \
			 wrote them; run that release or a later one.{hint}"
		));
	}

	deletes.map(Txn::try_execute).transpose()?;

	if !reaped.is_empty() {
		warn!(
			markers = %reaped,
			"Removed migration markers this build does not know, so the release that wrote \
			 them runs their steps again"
		);
	}

	if !ignored.is_empty() {
		debug_warn!(markers = %ignored, "Ignoring migration markers a newer release wrote");
	}

	Ok(())
}

/// Streams each namespaced marker this build does not know, with its stored
/// class.
///
/// A store without the namespace yields nothing, and an unknown layout is the
/// first item's error. An empty or unknown class byte is `None`. Each name
/// borrows the column's cursor, so a consumer copies it before polling again.
pub(crate) fn unknown(
	db: &Database,
) -> impl Stream<Item = Result<UnknownMarker<'_>>> + Send + '_ {
	once_stream(storage(db))
		.map_ok(move |storage| {
			storage
				.eq(&Storage::Namespace)
				.then(|| db[COLUMN].raw_stream())
		})
		.ready_try_filter_map(Ok)
		.try_flatten()
		.ready_try_filter_map(|(name, value)| {
			let unknown = registered(name).is_none();

			Ok(unknown.then(|| (name, Class::of(value))))
		})
}

/// Moves the loose markers into the namespace, staged in the caller's
/// transaction.
///
/// Each frozen name `global` holds is staged into `stepid_marker`, its payload
/// verbatim behind the marker's class byte; every frozen name is deleted from
/// `global`, present or not, and the `marker_layout` switch is staged. The
/// reads go to the database, not the transaction, so the caller stages no
/// frozen name itself. Nothing is written until the transaction executes.
///
/// # Errors
///
/// Any failed read other than a missing key.
#[cfg_attr(
	not(test),
	expect(
		dead_code,
		reason = "the state migration's commit composes it, live once the migration step is \
		          public"
	)
)]
pub(crate) async fn translate(db: &Database, txn: Txn) -> Result<Txn> {
	LOOSE
		.iter()
		.copied()
		.try_stream()
		.try_fold(txn, async |txn, marker| {
			let stamp = db["global"].get(marker.name).await.present()?;

			Ok(translated(db, txn, marker, stamp))
		})
		.await
		.map(|txn| switched(db, txn))
}

/// Stamps a new database's markers in the namespace, staged in the caller's
/// transaction.
///
/// Every marker a new database records as settled is staged with an empty
/// payload, every frozen name is deleted from `global` in case an older build
/// left one on a store without users, and the `marker_layout` switch is
/// staged. Nothing is read.
#[cfg_attr(
	not(test),
	expect(
		dead_code,
		reason = "fresh() stamps through it once the state migration is wired into startup"
	)
)]
pub(crate) fn stage_fresh(db: &Database, txn: Txn) -> Txn {
	let global = &db["global"];

	let stamped = MARKERS
		.iter()
		.copied()
		.fold(txn, |txn, marker| stage(db, txn, Storage::Namespace, marker, &[]));

	let cleared = LOOSE
		.iter()
		.copied()
		.fold(stamped, |txn, marker| deleted(txn, global, marker.name));

	switched(db, cleared)
}

/// Streams each frozen marker still stamped loose on a namespaced database.
///
/// Only an older build, or a sibling server stamping a name it shares, writes
/// one after the translation. A store without the namespace yields nothing,
/// and an unknown layout is the first item's error.
pub(crate) fn stranded(db: &Database) -> impl Stream<Item = Result<&'static Marker>> + Send + '_ {
	once_stream(storage(db))
		.map_ok(|storage| {
			storage
				.eq(&Storage::Namespace)
				.then(|| LOOSE.iter().copied().try_stream())
		})
		.ready_try_filter_map(Ok)
		.try_flatten()
		.try_filter_map(async |marker| {
			let present = loose_present(db, marker.name.as_bytes()).await?;

			Ok(present.then_some(marker))
		})
}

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
		.fold(db.txn(), |txn, (map, name)| deleted(txn, map, name))
		.try_execute()
		.map_err(Into::into)
}

/// Reports whether a key another server writes into `global` is present.
///
/// Such keys (`unembed_unsigned_info`, a sibling's lineage marker) never move
/// into the namespace, so this always reads `global`. Only a missing record is
/// absence; any other read error is logged and propagates.
pub(crate) async fn foreign_present(db: &Database, name: &[u8]) -> Result<bool> {
	loose_present(db, name)
		.await
		.inspect_err(|error| {
			let name = String::from_utf8_lossy(name);

			warn!(%name, %error, "Foreign database key failed to read");
		})
}

impl Marker {
	#[must_use]
	pub(crate) const fn new(name: &'static str, class: Class) -> Self { Self { name, class } }
}

/// Reads the class from a namespaced marker's first byte.
///
/// An empty value, or a byte this build does not know, has none.
#[implement(Class)]
fn of(value: &[u8]) -> Option<Self> {
	value
		.first()
		.and_then(|&byte| Self::try_from(byte).ok())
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

fn translated(db: &Database, txn: Txn, marker: &Marker, stamp: Option<Handle<'_>>) -> Txn {
	let txn = stamp
		.into_iter()
		.fold(txn, |txn, payload| stage(db, txn, Storage::Namespace, marker, &payload));

	deleted(txn, &db["global"], marker.name)
}

fn switched(db: &Database, txn: Txn) -> Txn {
	staged(txn, &db["global"], LAYOUT, [LAYOUT_VERSION])
}

/// Reports whether `name` is stored in the global column.
///
/// Only a missing record is absence; any other read error propagates.
pub(super) async fn loose_present(db: &Database, name: &[u8]) -> Result<bool> {
	db["global"]
		.get(name)
		.await
		.present()
		.map(|value| value.is_some())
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

fn staged<Key, Value>(mut txn: Txn, map: &Map, key: Key, value: Value) -> Txn
where
	Key: AsRef<[u8]>,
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

fn deleted<Key>(mut txn: Txn, map: &Map, key: Key) -> Txn
where
	Key: AsRef<[u8]>,
{
	txn.del_raw(map, key);
	txn
}

#[implement(Unknowns)]
fn add(self, db: &Database, name: &[u8], class: Option<Class>, writable: bool) -> Self {
	match class {
		| Some(Class::Compatible { reap: true }) if writable => self.reap(db, name),
		| Some(Class::ReadOnly) if writable => self.refuse(name, class),
		| Some(Class::Compatible { .. } | Class::ReadOnly) => self.ignore(name),
		| Some(Class::Incompatible) | None => self.refuse(name, class),
	}
}

#[implement(Unknowns)]
fn reap(self, db: &Database, name: &[u8]) -> Self {
	let deletes = self.deletes.unwrap_or_else(|| db.txn());

	Self {
		deletes: Some(deleted(deletes, &db[COLUMN], name)),
		reaped: listed(self.reaped, shown(name)),
		..self
	}
}

#[implement(Unknowns)]
fn refuse(self, name: &[u8], class: Option<Class>) -> Self {
	let name = shown(name);
	let label = class_label(class);

	Self {
		refused: listed(self.refused, format_args!("{name} ({label})")),
		refuses_read_only: self.refuses_read_only || class != Some(Class::ReadOnly),
		..self
	}
}

/// Names a stored class for an operator, or says it does not decode.
///
/// A missing class byte, or one this build does not know, has no class, so the
/// operator reads that the marker's class is unreadable.
pub(crate) fn class_label(class: Option<Class>) -> &'static str {
	class.map_or(UNREADABLE, Class::label)
}

/// Names the class for an operator reading a refusal.
///
/// Each class has its own label, so a reaped compatible marker reads apart
/// from an ordinary one.
#[implement(Class)]
pub(crate) fn label(self) -> &'static str {
	match self {
		| Self::Compatible { reap: false } => "compatible",
		| Self::Compatible { reap: true } => "compatible, reaped",
		| Self::ReadOnly => "read-only compatible",
		| Self::Incompatible => "incompatible",
	}
}

#[implement(Unknowns)]
fn ignore(self, name: &[u8]) -> Self {
	Self {
		ignored: listed(self.ignored, shown(name)),
		..self
	}
}

/// Renders a stored name for a log, refusal or report, quoting an empty one so
/// it is still seen.
///
/// A name that is not UTF-8 shows replacement characters for its undecodable
/// bytes.
pub(crate) fn shown(name: &[u8]) -> Cow<'_, str> {
	if name.is_empty() {
		Cow::Borrowed(EMPTY_NAME)
	} else {
		String::from_utf8_lossy(name)
	}
}

fn listed<Entry>(mut list: String, entry: Entry) -> String
where
	Entry: fmt::Display,
{
	let separator = if list.is_empty() { "" } else { ", " };

	write!(list, "{separator}{entry}").expect("written to a String");
	list
}
