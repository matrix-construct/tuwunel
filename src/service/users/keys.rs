use std::{
	borrow::Cow,
	collections::{BTreeMap, BTreeSet},
	iter::once,
	mem::take,
	sync::Arc,
};

use futures::{
	Stream, StreamExt, TryFutureExt, TryStreamExt,
	future::{join, ready, try_join3},
	pin_mut,
};
use ruma::{
	AnyKeyName, Base64PublicKeyOrDeviceId, CrossSigningOrDeviceSignatures, DeviceId,
	OneTimeKeyAlgorithm, OneTimeKeyId, OwnedDeviceId, OwnedOneTimeKeyId, OwnedRoomId,
	OwnedServerName, OwnedSigningKeyId, OwnedUserId, RoomId, SigningKeyId, UInt, UserId,
	encryption::{CrossSigningKey, DeviceKeys, OneTimeKey},
	serde::{Base64, Raw, base64::Standard},
	signatures::{
		VerificationError, to_canonical_json_string_for_signing, verify_canonical_json_bytes,
	},
};
use serde::{Deserialize, Serialize};
use serde_json::value::{RawValue as RawJsonValue, to_raw_value};
use tuwunel_core::{
	Err, Error, Result, boxed, debug,
	debug::INFO_SPAN_LEVEL,
	debug_error, debug_warn, err, implement,
	itertools::Itertools,
	smallvec::SmallVec,
	utils::{
		BoolExt, IterStream, MutexMapGuard, ReadyExt,
		result::{LogErr, NotFound},
		stream::{BroadbandExt, TryIgnore, TryReadyExt, TryWidebandExt, WidebandExt},
		to_canonical_object,
	},
	warn,
};
use tuwunel_database::{
	Deserialized, Ignore, Interfix, Json, Map, Txn, deserialize_from_slice, deserialize_key,
	serialize_key, serialize_to_vec,
};

use super::device::DeviceLock;

type Servers = SmallVec<[OwnedServerName; 1]>;
type Signatures = SmallVec<[(String, String); 1]>;
type KeyLocks = SmallVec<[DeviceLock; 3]>;
type OneTimeKeysLock = MutexMapGuard<(OwnedUserId, OwnedDeviceId), ()>;
type ParsedKey<'a> = (&'a Raw<CrossSigningKey>, String, &'a Arc<Map>);
type ParsedKeys<'a> = SmallVec<[ParsedKey<'a>; 3]>;
type LabelledKey<'a> = (&'a Raw<CrossSigningKey>, &'static str, &'a Arc<Map>);
type FallbackUpload<'a> = (&'a OneTimeKeyId, &'a Raw<OneTimeKey>);
type FallbackUploads<'a> = SmallVec<[FallbackUpload<'a>; 1]>;
type ClaimedKey = (OwnedOneTimeKeyId, Raw<OneTimeKey>);
type DeviceKeysUpdate<'a> = Option<Cow<'a, Raw<DeviceKeys>>>;
type KeyWrite<'a> = (&'a Raw<CrossSigningKey>, &'a str, &'a Arc<Map>);
type CrossSigningKeys = SmallVec<[Raw<CrossSigningKey>; 3]>;
type UploadedKeys<'a> = [Option<&'a Raw<CrossSigningKey>>; 3];
type SignaturesOfBoth = (CrossSigningOrDeviceSignatures, CrossSigningOrDeviceSignatures);
type Signature = (OwnedUserId, OwnedSigningKeyId<Base64PublicKeyOrDeviceId>, String);
type JsonObject = serde_json::Map<String, serde_json::Value>;
type RawFields<'a> = BTreeMap<String, &'a RawJsonValue>;

/// Mutation announced to clients and federation peers.
///
/// Device identifiers are borrowed at mutation sites and owned in stored records.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeviceListChange<D> {
	/// A device was created or its keys or metadata changed.
	Device(D),

	/// A device was removed.
	Deleted(D),

	/// Cross-signing keys or their signatures changed.
	CrossSigning,

	/// Peers must fetch the user's device-list snapshot.
	Resync,
}

/// Durable detail for one local user's device-list notification.
///
/// Cross-signing changes retain the current stream position without advancing it.
#[derive(Debug, Eq, PartialEq)]
pub struct DeviceListRecord {
	/// Mutation associated with the notification count.
	pub change: DeviceListChange<OwnedDeviceId>,

	/// Per-user stream position after the mutation.
	pub stream_id: u64,
}

enum DeviceListChangeKind {
	Resync = 0,
	Device = 1,
	Deleted = 2,
	CrossSigning = 3,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum KeyRole {
	Device,
	CrossSigningRoot,
	SelfSigning,
	UserSigning,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SignatureWrite {
	Merge,
	ReplaceSender,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SignatureAction {
	Ignore,
	Reject,
	Write(KeyRole, SignatureWrite),
}

/// An MSC2732 fallback key, stored under `(user, device, algorithm)` in
/// `userdeviceidalgorithm_fallback`.
///
/// Fallback keys are not deleted on claim; the first claim rewrites the row
/// with `used = true`, and an identical upload leaves the row as it is.
#[derive(Debug, Deserialize, Serialize)]
struct FallbackEntry {
	key_id: OwnedOneTimeKeyId,
	key: Raw<OneTimeKey>,
	used: bool,
}

/// Borrows the key ID and key from the upload request.
///
/// The serialized fields must match [`FallbackEntry`], so stored uploads read
/// back as one.
#[derive(Serialize)]
struct UploadedFallback<'a> {
	key_id: &'a OneTimeKeyId,
	key: &'a Raw<OneTimeKey>,
	used: bool,
}

/// Row-key shape of `onetimekeyid4225_otk`: per-device pool keyed by
/// upload-order count for MSC4225 ordering.
type OtkRowKey<'a> = (&'a UserId, &'a DeviceId, u64, &'a OneTimeKeyId);

/// Stores a device's newly uploaded one-time keys, skipping any it already
/// holds.
///
/// Keys are taken in the map's order up to `limit`, an already held one counting
/// toward it. The device's key lock is held from the duplicate check through the
/// commit, so concurrent uploads of one key store it once. A failed read of the
/// pool fails the upload with nothing stored, so a held key is never stored
/// twice. Without the MSC4225 pool column nothing is stored.
#[implement(super::Service)]
pub async fn add_one_time_keys(
	&self,
	user_id: &UserId,
	device_id: &DeviceId,
	keys: &BTreeMap<OwnedOneTimeKeyId, Raw<OneTimeKey>>,
	limit: usize,
) -> Result {
	let Some(otk) = self.db.onetimekeyid4225_otk.as_ref() else {
		return Ok(());
	};

	let window_len = keys.len().min(limit);
	let Some(window_end) = window_len
		.checked_sub(1)
		.and_then(|last| keys.keys().nth(last))
	else {
		return Ok(());
	};

	let _lock = self.lock_one_time_keys(user_id, device_id).await;
	let prefix = (user_id, device_id, Interfix);
	let held = otk
		.keys_prefix(&prefix)
		.ready_try_filter(|(.., id): &OtkRowKey<'_>| *id <= &**window_end)
		.ready_try_filter_map(|(.., id)| Ok(keys.get_key_value(id).map(|(id, _)| id)))
		.map_err(Err)
		.ready_try_fold(BTreeSet::new(), |mut held, id| {
			held.insert(id);

			// The window's last distinct key ends the scan as `Err(Ok(set))`.
			if held.len() < window_len {
				Ok(held)
			} else {
				Err(Ok(held))
			}
		})
		.or_else(ready)
		.await?;

	let mut txn = self.services.db.txn();
	// Hold the oldest permit so the retirement frontier cannot pass this batch
	// before commit.
	let mut oldest_count = None;
	let mut last_count = None;

	let uploaded = keys
		.iter()
		.take(limit)
		.filter(|(id, _)| !held.contains(id));

	for (id, key) in uploaded {
		let Ok(()) = self
			.check_uploaded_key(user_id, device_id, id, key)
			.await
		else {
			continue;
		};

		let count = self.services.globals.next_count();

		stage_one_time_key(&mut txn, otk, (user_id, device_id, *count, id), key);
		last_count = Some(*count);
		oldest_count = oldest_count.or(Some(count));
	}

	if let Some(count) = last_count {
		txn.raw_put(&self.db.userid_lastonetimekeyupdate, user_id, count);
	}

	txn.execute();
	drop(oldest_count);

	Ok(())
}

/// Locks one device's one-time and fallback keys against concurrent uploads and
/// claims.
///
/// An upload checks the keys the device already holds and a claim reads the key
/// it changes, so each acts on the keys only while no other upload or claim
/// changes them.
#[implement(super::Service)]
pub(super) async fn lock_one_time_keys(
	&self,
	user_id: &UserId,
	device_id: &DeviceId,
) -> OneTimeKeysLock {
	let key = (user_id.to_owned(), device_id.to_owned());

	self.updating_one_time_keys.lock(&key).await
}

/// Validates an uploaded one-time or fallback key before it is staged.
///
/// Its device must exist, and its JSON must parse as a key.
#[implement(super::Service)]
async fn check_uploaded_key(
	&self,
	user_id: &UserId,
	device_id: &DeviceId,
	key_id: &OneTimeKeyId,
	key: &Raw<OneTimeKey>,
) -> Result {
	if !self.device_exists(user_id, device_id).await {
		return Err!(Database(error!(
			?user_id,
			?device_id,
			"User does not exist or device has no metadata."
		)));
	}

	key.deserialize()
		.map(drop)
		.map_err(Error::from)
		.inspect_err(|error| {
			debug_error!(?key_id, ?key, %error, "Invalid key JSON submitted by client, skipping.");
		})
}

/// Stages one uploaded key in the device's pool.
///
/// MSC4225: RocksDB iterates the (user, device) prefix in count_be ascending
/// order, so /keys/claim issues one-time keys in the order they were uploaded.
fn stage_one_time_key(
	txn: &mut Txn,
	otk: &Map,
	(user_id, device_id, count, id): OtkRowKey<'_>,
	key: &Raw<OneTimeKey>,
) {
	txn.put(otk, (user_id, device_id, count, id.as_str()), Json(key));
}

/// Stores a device's newly uploaded fallback keys, each replacing the device's
/// key for its algorithm.
///
/// Of an upload's keys for one algorithm, adjacent in its ID-sorted map, only
/// the last counts. One whose ID and JSON both equal the stored key's is
/// skipped, so a client resending a key already served does not see it offered
/// as unused again. The device's key lock is held through the commit, so a
/// claim reading the key meanwhile cannot write it back over the replacement.
#[implement(super::Service)]
pub async fn add_fallback_keys<'a, Keys>(
	&self,
	user_id: &UserId,
	device_id: &DeviceId,
	keys: Keys,
) -> Result
where
	Keys: Iterator<Item = (&'a OneTimeKeyId, &'a Raw<OneTimeKey>)> + Send + 'a,
{
	let fallback = &self.db.userdeviceidalgorithm_fallback;
	// Send generality: an adapter holding the caller's items cannot cross an await.
	let keys: FallbackUploads<'a> = keys
		.coalesce(|prev, next| match prev.0.algorithm() == next.0.algorithm() {
			| true => Ok(next),
			| false => Err((prev, next)),
		})
		.collect();

	let _lock = self.lock_one_time_keys(user_id, device_id).await;
	let changes: FallbackUploads<'a> = keys
		.into_iter()
		.stream()
		.wide_then(|upload| self.fallback_change(user_id, device_id, upload))
		.ready_try_filter_map(Ok)
		.try_collect()
		.await?;

	let mut txn = self.services.db.txn();
	// Hold the oldest permit so the retirement frontier cannot pass this batch
	// before commit.
	let mut oldest_count = None;
	let mut last_count = None;

	for (id, key) in changes {
		let count = self.services.globals.next_count();

		stage_fallback_key(&mut txn, fallback, (user_id, device_id, id), key);
		last_count = Some(*count);
		oldest_count = oldest_count.or(Some(count));
	}

	if let Some(count) = last_count {
		txn.raw_put(&self.db.userid_lastonetimekeyupdate, user_id, count);
	}

	txn.execute();
	drop(oldest_count);

	Ok(())
}

/// Returns an uploaded fallback key when storing it would change the device's
/// key for its algorithm.
///
/// A key with invalid JSON is dropped. So is one whose ID and exact JSON text
/// equal the stored key's, which keeps a served key marked used; a differently
/// serialized copy of it is written again. A stored row that does not decode is
/// replaced, and any other read error fails the upload.
#[implement(super::Service)]
#[tracing::instrument(level = "trace", skip(self, upload))]
async fn fallback_change<'a>(
	&self,
	user_id: &UserId,
	device_id: &DeviceId,
	upload: FallbackUpload<'a>,
) -> Result<Option<FallbackUpload<'a>>> {
	let (key_id, key) = upload;
	let Ok(()) = self
		.check_uploaded_key(user_id, device_id, key_id, key)
		.await
	else {
		return Ok(None);
	};

	let stored = self
		.db
		.userdeviceidalgorithm_fallback
		.qry(&(user_id, device_id, key_id.algorithm()))
		.await
		.optional()?;

	let unchanged = stored
		.as_ref()
		.map(Deserialized::deserialized)
		.and_then(Result::ok)
		.is_some_and(|Json(entry): Json<FallbackEntry>| {
			entry.key_id == key_id && entry.key.json().get() == key.json().get()
		});

	let change = unchanged.is_false().then_some(upload);

	Ok(change)
}

fn stage_fallback_key(
	txn: &mut Txn,
	fallback: &Map,
	(user_id, device_id, key_id): (&UserId, &DeviceId, &OneTimeKeyId),
	key: &Raw<OneTimeKey>,
) {
	txn.put(
		fallback,
		(user_id, device_id, key_id.algorithm()),
		Json(UploadedFallback { key_id, key, used: false }),
	);
}

/// Claims a device's key of one algorithm: its oldest one-time key, or its
/// fallback key when the pool holds none.
///
/// MSC2732: only an empty pool falls back, and a failed read of the pool fails
/// the claim. The device's key lock is held from the pool read through the
/// fallback read, so an upload cannot land between them and leave a one-time
/// key behind a served fallback key. With neither key the claim errs as not
/// found.
#[implement(super::Service)]
#[tracing::instrument(level = "trace", skip(self))]
pub async fn claim_one_time_key(
	&self,
	user_id: &UserId,
	device_id: &DeviceId,
	algorithm: &OneTimeKeyAlgorithm,
) -> Result<ClaimedKey> {
	let lock = self.lock_one_time_keys(user_id, device_id).await;

	match self
		.take_one_time_key(&lock, user_id, device_id, algorithm)
		.await
	{
		| Err(e) if e.is_missing() =>
			self.take_fallback_key(&lock, user_id, device_id, algorithm)
				.await,
		| claimed => claimed,
	}
}

/// Takes a device's oldest one-time key of one algorithm, removing it from the
/// pool.
///
/// The caller holds the device's key lock. An empty pool errs as not found,
/// and any other read error is returned as it is. The removal commits together
/// with the mark that wakes the device's syncs, and a claim that finds no key
/// writes neither. If the stored key fails to decode, the claim returns an
/// error and the row stays deleted.
#[implement(super::Service)]
async fn take_one_time_key(
	&self,
	_lock: &OneTimeKeysLock,
	user_id: &UserId,
	device_id: &DeviceId,
	algorithm: &OneTimeKeyAlgorithm,
) -> Result<ClaimedKey> {
	let Some(otk) = self.db.onetimekeyid4225_otk.as_ref() else {
		return Err!(Request(NotFound("No one-time-key found")));
	};

	// Taken before the scan, so the pool read is never older than the mark's count.
	let mark = self.services.globals.next_count();
	let prefix = (user_id, device_id, Interfix);
	let one_time_keys = otk
		.stream_prefix(&prefix)
		.ready_try_filter(|(row, _): &(OtkRowKey<'_>, &[u8])| row.3.algorithm() == *algorithm);

	pin_mut!(one_time_keys);
	let (row, val) = one_time_keys
		.try_next()
		.await?
		.ok_or_else(|| err!(Request(NotFound("No one-time-key found"))))?;

	self.claim_txn(user_id, *mark, |txn| txn.del(otk, row))
		.execute();

	drop(mark);

	let (.., id) = row;

	Ok((id.into(), serde_json::from_slice(val)?))
}

/// Serves a device's fallback key for one algorithm and marks it used.
///
/// MSC2732: the key stays to be served again until the device replaces it. Only
/// the first claim rewrites it, together with the mark that wakes the device's
/// syncs. The caller holds the device's key lock through the read and the
/// rewrite, so a claim never puts back a key an upload replaced meanwhile.
#[implement(super::Service)]
async fn take_fallback_key(
	&self,
	_lock: &OneTimeKeysLock,
	user_id: &UserId,
	device_id: &DeviceId,
	algorithm: &OneTimeKeyAlgorithm,
) -> Result<ClaimedKey> {
	let key = (user_id, device_id, algorithm);
	let fallback = &self.db.userdeviceidalgorithm_fallback;
	let entry: FallbackEntry = fallback
		.qry(&key)
		.await
		.deserialized::<Json<_>>()
		.map(|Json(entry)| entry)
		.map_err(|_| err!(Request(NotFound("No fallback key found"))))?;

	let unused = entry.used.is_false();
	let entry = FallbackEntry { used: true, ..entry };

	if unused {
		let mark = self.services.globals.next_count();

		self.claim_txn(user_id, *mark, |txn| txn.put(fallback, key, Json(&entry)))
			.execute();

		drop(mark);
	}

	Ok((entry.key_id, entry.key))
}

/// Stages a claim's change to a device's keys with the mark that announces it.
///
/// Both commit at once, so a sync the mark wakes reads the keys as changed.
#[implement(super::Service)]
fn claim_txn<Change>(&self, user_id: &UserId, count: u64, change: Change) -> Txn
where
	Change: FnOnce(&mut Txn),
{
	let mut txn = self.services.db.txn();

	change(&mut txn);
	txn.raw_put(&self.db.userid_lastonetimekeyupdate, user_id, count);
	txn
}

/// Streams the algorithms of a device's fallback keys that no claim has used.
///
/// The scan ends at the device's own rows, so a device whose ID extends this
/// one's contributes none.
#[implement(super::Service)]
pub fn unused_fallback_key_algorithms<'a>(
	&'a self,
	user_id: &'a UserId,
	device_id: &'a DeviceId,
) -> impl Stream<Item = OneTimeKeyAlgorithm> + Send + 'a {
	type KeyVal = ((Ignore, Ignore, OneTimeKeyAlgorithm), Json<FallbackEntry>);

	let prefix = (user_id, device_id, Interfix);

	self.db
		.userdeviceidalgorithm_fallback
		.stream_prefix(&prefix)
		.ignore_err()
		.ready_filter_map(|((_, _, algorithm), Json(entry)): KeyVal| {
			entry.used.is_false().then_some(algorithm)
		})
}

#[implement(super::Service)]
pub async fn last_one_time_keys_update(&self, user_id: &UserId) -> u64 {
	self.db
		.userid_lastonetimekeyupdate
		.get(user_id)
		.await
		.deserialized()
		.unwrap_or(0)
}

#[implement(super::Service)]
pub async fn count_one_time_keys(
	&self,
	user_id: &UserId,
	device_id: &DeviceId,
) -> BTreeMap<OneTimeKeyAlgorithm, UInt> {
	let Some(otk) = self.db.onetimekeyid4225_otk.as_ref() else {
		// Without the MSC4225 column this node cannot observe the authoritative
		// pool, so preserve "unknown" instead of falsely reporting zero keys.
		return BTreeMap::new();
	};

	let prefix = (user_id, device_id, Interfix);
	let algorithm_counts: BTreeMap<OneTimeKeyAlgorithm, UInt> = otk
		.keys_prefix(&prefix)
		.ignore_err()
		.ready_fold(BTreeMap::new(), |mut acc, (.., id): OtkRowKey<'_>| {
			let count: &mut UInt = acc.entry(id.algorithm()).or_default();
			*count = count.saturating_add(1_u32.into());
			acc
		})
		.await;

	let total = algorithm_counts
		.values()
		.copied()
		.map(TryInto::try_into)
		.filter_map(Result::ok)
		.fold(0_usize, usize::saturating_add);

	let limit = self.services.config.encryption.one_time_key_limit;

	if let Some(excess) = total.checked_sub(limit).filter(|&n| n > 0) {
		self.prune_one_time_keys(user_id, device_id, excess)
			.await;
	}

	complete_one_time_key_counts(algorithm_counts)
}

/// Keep zero-count algorithms visible to clients after an OTK pool is drained.
///
/// An empty map is omitted from `/sync` by ruma. Some clients interpret an
/// omitted count as "unknown" and therefore do not replenish a
/// previously-uploaded Olm account. Only `signed_curve25519` is seeded,
/// matching Synapse; clients do not maintain unsigned curve25519 keys.
fn complete_one_time_key_counts(
	mut counts: BTreeMap<OneTimeKeyAlgorithm, UInt>,
) -> BTreeMap<OneTimeKeyAlgorithm, UInt> {
	counts
		.entry(OneTimeKeyAlgorithm::SignedCurve25519)
		.or_default();
	counts
}

/// MSC4225: drop the `excess` oldest rows for this `(user, device)`. Forward
/// iteration over the prefix runs in count_be ascending order, so
/// `take(excess)` yields the earliest-uploaded rows.
#[implement(super::Service)]
pub async fn prune_one_time_keys(&self, user_id: &UserId, device_id: &DeviceId, excess: usize) {
	let Some(otk) = self.db.onetimekeyid4225_otk.as_ref() else {
		return;
	};

	let prefix = (user_id, device_id, Interfix);
	otk.keys_prefix(&prefix)
		.ignore_err()
		.take(excess)
		.ready_for_each(|row: OtkRowKey<'_>| {
			otk.del(row);
		})
		.await;
}

/// Drops every one-time key still outstanding for this `(user, device)`.
///
/// Device removal has to reach the pool as well as the MSC2732 fallback key,
/// or a claim against the deleted device still succeeds from the rows left
/// behind.
#[implement(super::Service)]
pub async fn remove_one_time_keys(&self, user_id: &UserId, device_id: &DeviceId) {
	let Some(otk) = self.db.onetimekeyid4225_otk.as_ref() else {
		return;
	};

	otk.del_prefix(&(user_id, device_id, Interfix))
		.await;
}

/// Drops the one-time keys of every local device, or of one user's devices,
/// and returns how many keys it dropped and from how many devices.
///
/// A database restored from an older backup again holds the keys claimed since
/// the backup was taken, and `/keys/claim` would issue them a second time.
/// Their devices discarded the private halves on first use, so a session
/// opened with one of them cannot be decrypted. An empty pool issues none: a
/// client sees a count of zero at its next sync and uploads new keys, and a
/// claim before then is served the device's fallback key, which this leaves in
/// place. A device that never syncs, such as a dehydrated device, keeps only
/// that fallback key until it is replaced. Removing the fallback key would
/// leave the device unreachable for new sessions until it uploads again, so it
/// stays even though a restored one can itself be stale: some clients rotate it
/// on a timer, and a backup older than the last rotation restores a key the
/// device no longer holds.
///
/// Every row of the pool goes, including one whose device is gone and one that
/// does not parse as a key. The scan's own errors are returned rather than
/// skipped, so a clearing that did not see the whole pool is never reported as
/// done. Each user whose keys went is marked as changed, which wakes their
/// syncs, in the same atomic batch as the removal; a clearing cut short
/// therefore leaves the whole pool for a retry rather than an empty one whose
/// clients were never told.
#[implement(super::Service)]
pub async fn clear_one_time_keys(&self, user_id: Option<&UserId>) -> Result<(usize, usize)> {
	let Some(otk) = self.db.onetimekeyid4225_otk.as_ref() else {
		return Err!(Database("one-time-key column unavailable"));
	};

	// An empty prefix spans the whole pool.
	let prefix = user_id
		.map(|user_id| serialize_key((user_id, Interfix)))
		.transpose()?
		.unwrap_or_default();

	let rows: Vec<Vec<u8>> = otk
		.raw_keys_prefix(&prefix)
		.map_ok(<[u8]>::to_vec)
		.try_collect()
		.await?;

	// Rows sort by user then device, so each device's rows are adjacent.
	let devices = || {
		rows.iter()
			.filter_map(|row| deserialize_key::<OtkRowKey<'_>>(row).ok())
			.map(|(user_id, device_id, ..)| (user_id, device_id))
			.dedup()
	};

	let users = devices().map(|(user_id, _)| user_id).dedup();

	// Held until the batch commits, as `add_one_time_keys` holds its own, so the
	// retirement frontier cannot pass it first. Taken after the scan, since the
	// mark carries no snapshot of the rows and the hold should stay short.
	let count = self.services.globals.next_count();

	self.clear_txn(otk, &rows, users, *count)
		.try_execute()?;

	drop(count);

	Ok((rows.len(), devices().count()))
}

#[implement(super::Service)]
fn clear_txn<'a, Users>(&self, otk: &Map, rows: &[Vec<u8>], users: Users, count: u64) -> Txn
where
	Users: Iterator<Item = &'a UserId>,
{
	let mark = &self.db.userid_lastonetimekeyupdate;
	let mut txn = self.services.db.txn();

	txn.extend(rows.iter().map(|row| (otk, row)));
	txn.extend(users.map(|user_id| (&**mark, user_id, count.to_be_bytes())));

	txn
}

/// Stores a device's identity keys in place of any it had.
///
/// The same keys sent again keep the signatures they gained meanwhile, and
/// neither write nor announce anything unless they bring a new one. The device
/// lock covers the read and the write, so no signature merged on the same row
/// is lost, and a device already removed gets no keys back. A device or stored
/// keys that cannot be read fail the call.
#[implement(super::Service)]
pub async fn add_device_keys(
	&self,
	user_id: &UserId,
	device_id: &DeviceId,
	device_keys: &Raw<DeviceKeys>,
) -> Result {
	let _lock = self.lock_device(user_id, device_id).await;

	if !self.try_device_exists(user_id, device_id).await? {
		debug_warn!(%user_id, %device_id, "Not storing keys for a removed device.");
		return Ok(());
	}

	let key = (user_id, device_id);
	let stored = self.db.keyid_key.qry(&key).await.present()?;
	let device_keys = match stored {
		| None => Some(Cow::Borrowed(device_keys)),
		| Some(stored) => merge_device_keys(&stored, device_keys)?,
	};

	let Some(device_keys) = device_keys else {
		debug!(%user_id, %device_id, "Ignoring uploaded device keys that change nothing.");
		return Ok(());
	};

	self.db.keyid_key.put(key, Json(device_keys));
	self.mark_device_key_update(user_id, DeviceListChange::Device(device_id))
		.await;

	Ok(())
}

/// Whether an uploaded cross-signing key is the stored one sent again.
///
/// All that signatures cover must be the same, and each signature sent must be
/// stored. A stored key may have more, such as those of other users.
///
/// Given the `root` key that signs both, an upload without the signature it
/// needs is taken as new, and then refused. It needs the root key's if the
/// stored key has that, and otherwise the same ones by the owner.
pub fn is_same_upload(
	stored: &Raw<CrossSigningKey>,
	uploaded: &Raw<CrossSigningKey>,
	root: Option<&CrossSigningKey>,
) -> Result<bool> {
	let Some((stored, uploaded)) = signatures_if_same(stored, uploaded)? else {
		return Ok(false);
	};

	let signed = root.is_none_or(|root| is_signed_alike(&stored, &uploaded, root));

	Ok(signed && includes(&stored, &uploaded))
}

/// Returns the signatures of both copies of a key, or nothing when what the
/// signatures cover differs.
fn signatures_if_same(
	stored: &Raw<CrossSigningKey>,
	uploaded: &Raw<CrossSigningKey>,
) -> Result<Option<SignaturesOfBoth>> {
	if !same_signed_part(
		&stored.deserialize_as_unchecked()?,
		&uploaded.deserialize_as_unchecked()?,
	) {
		return Ok(None);
	}

	let stored = stored.deserialize()?.signatures;
	let uploaded = uploaded.deserialize()?.signatures;

	Ok(Some((stored, uploaded)))
}

/// Returns what to store for device keys uploaded over the stored ones, or
/// nothing when they change nothing.
///
/// A signature covers everything but `signatures` and `unsigned`, so the stored
/// ones stay only while the rest is the same. nheko needs that: it leaves out
/// the cross-signing signature when it uploads its keys again
/// (<https://github.com/Nheko-Reborn/nheko/issues/1908>). An uploaded signature
/// replaces the stored one of the same key.
fn merge_device_keys<'a>(
	stored: &[u8],
	uploaded: &'a Raw<DeviceKeys>,
) -> Result<DeviceKeysUpdate<'a>> {
	let damaged =
		|error| err!(Database(debug_warn!(%error, "Failed to read the stored device keys.")));

	let DeviceKeys { signatures, .. } = serde_json::from_slice(stored).map_err(damaged)?;
	let stored: JsonObject = serde_json::from_slice(stored).map_err(damaged)?;
	let new_signatures = uploaded.deserialize()?.signatures;
	let object: JsonObject = uploaded.deserialize_as_unchecked()?;

	if !same_signed_part(&stored, &object) {
		return Ok(Some(Cow::Borrowed(uploaded)));
	}

	if includes(&signatures, &new_signatures) {
		return Ok(None);
	}

	with_signatures(object, &merge_signatures(signatures, new_signatures))
		.map(Cow::Owned)
		.map(Some)
}

fn same_signed_part(one: &JsonObject, other: &JsonObject) -> bool {
	signed_fields(one)
		.count()
		.eq(&signed_fields(other).count())
		&& signed_fields(one).all(|(field, value)| other.get(field) == Some(value))
}

/// The fields of a key object that its signatures cover.
///
/// They come in the object's own order.
fn signed_fields(key: &JsonObject) -> impl Iterator<Item = (&String, &serde_json::Value)> {
	key.iter()
		.filter(|(field, _)| !matches!(field.as_str(), "signatures" | "unsigned"))
}

// After a reset, a stored key may still carry the signature of the key replaced.
fn is_signed_alike(
	stored: &CrossSigningOrDeviceSignatures,
	uploaded: &CrossSigningOrDeviceSignatures,
	root: &CrossSigningKey,
) -> bool {
	if is_signed_by(stored, root) {
		return is_signed_by(uploaded, root);
	}

	stored
		.get(&root.user_id)
		.eq(&uploaded.get(&root.user_id))
}

fn is_signed_by(signatures: &CrossSigningOrDeviceSignatures, root: &CrossSigningKey) -> bool {
	let is_root = |signer: &str| {
		root.keys
			.keys()
			.any(|key_id| key_id.as_str() == signer)
	};

	signatures
		.get(&root.user_id)
		.into_iter()
		.flat_map(BTreeMap::keys)
		.any(|signer| is_root(signer.as_str()))
}

fn includes(
	stored: &CrossSigningOrDeviceSignatures,
	uploaded: &CrossSigningOrDeviceSignatures,
) -> bool {
	beside_stored(stored, uploaded).all(|(stored, uploaded)| stored == Some(uploaded))
}

/// Pairs each uploaded signature with the one stored for its signer and key ID.
fn beside_stored<'a>(
	stored: &'a CrossSigningOrDeviceSignatures,
	uploaded: &'a CrossSigningOrDeviceSignatures,
) -> impl Iterator<Item = (Option<&'a String>, &'a String)> {
	uploaded.iter().flat_map(|(signer, signatures)| {
		let stored = stored.get(signer);

		signatures
			.iter()
			.map(move |(key_id, signature)| (stored.and_then(|of| of.get(key_id)), signature))
	})
}

/// Merges signatures per signer and key ID.
///
/// The later ones win where both carry one.
fn merge_signatures<Later>(
	mut earlier: CrossSigningOrDeviceSignatures,
	later: Later,
) -> CrossSigningOrDeviceSignatures
where
	Later: IntoIterator<Item = Signature>,
{
	earlier.extend(later);
	earlier
}

fn with_signatures<T>(
	mut key: JsonObject,
	signatures: &CrossSigningOrDeviceSignatures,
) -> Result<Raw<T>> {
	key.insert("signatures".into(), serde_json::to_value(signatures)?);

	Ok(Raw::from_json_value(&key.into()))
}

/// Stores a user's cross-signing keys and points the user at them.
///
/// Every key given is parsed before any is written, and a key not given keeps
/// the one stored. A local user's upload is refused whole when a key is not
/// named by its public key, has the ID of one of their devices, or lacks the
/// signature it needs from the master key. A protected account's is refused
/// whole when a key would do more than add signatures to the stored one.
/// `notify` announces the keys on the device list once written.
#[implement(super::Service)]
pub async fn add_cross_signing_keys(
	&self,
	user_id: &UserId,
	master_key: &Option<Raw<CrossSigningKey>>,
	self_signing_key: &Option<Raw<CrossSigningKey>>,
	user_signing_key: &Option<Raw<CrossSigningKey>>,
	notify: bool,
) -> Result {
	let is_local = self.services.globals.user_is_local(user_id);

	// Held from the check to the write, so no root key is replaced in between.
	let _lock = self.replacing_keys.lock(user_id).await;
	let uploaded = [master_key, self_signing_key, user_signing_key].map(Option::as_ref);

	self.check_protected_keys(user_id, uploaded)
		.await?;

	let keys: ParsedKeys<'_> = self
		.keys_by_role(uploaded)
		.map(|key| parse_uploaded(key, is_local))
		.collect::<Result<_>>()?;

	if is_local {
		let signed = [self_signing_key, user_signing_key];

		self.check_signed_by_master_key(user_id, master_key.as_ref(), signed)
			.await?;
	}

	self.store_cross_signing_keys(user_id, &keys)
		.await?;

	if notify {
		self.mark_device_key_update(user_id, DeviceListChange::CrossSigning)
			.await;
	}

	Ok(())
}

/// Refuses uploaded keys that would change those a protected account stores.
///
/// `uploaded` holds the master, self-signing and user-signing key, as far as
/// the upload carries them. A key of a role the account has none of is accepted
/// unless the account has that key in another role, and any other may only add
/// signatures to the stored one. A stored key that cannot be read fails the
/// check.
///
/// The answer still holds at the write only if the caller keeps the user's
/// `replacing_keys` lock until then.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub async fn check_protected_keys(&self, user_id: &UserId, uploaded: UploadedKeys<'_>) -> Result {
	if !self
		.services
		.config
		.encryption
		.protects_cross_signing(user_id)
	{
		return Ok(());
	}

	self.keys_by_role(uploaded)
		.try_stream()
		.try_for_each(async |(key, label, pointers)| {
			self.keeps_stored_key(user_id, key, label, pointers)
				.await?
				.into_option()
				.ok_or_else(|| protected_refusal(user_id, label))
		})
		.await
}

#[implement(super::Service)]
fn keys_by_role<'a>(
	&'a self,
	[master_key, self_signing_key, user_signing_key]: UploadedKeys<'a>,
) -> impl Iterator<Item = LabelledKey<'a>> + Send {
	[
		(master_key, "Master", &self.db.userid_masterkeyid),
		(self_signing_key, "Self-signing", &self.db.userid_selfsigningkeyid),
		(user_signing_key, "User-signing", &self.db.userid_usersigningkeyid),
	]
	.into_iter()
	.filter_map(|(key, label, pointers)| Some((key?, label, pointers)))
}

/// Whether an uploaded key leaves every cross-signing key the user has as it
/// is, but for signatures it adds.
///
/// Keys share one row space by public key, so a key of a role the user has none
/// of must not name the row of a key they have in another role.
#[implement(super::Service)]
async fn keeps_stored_key(
	&self,
	user_id: &UserId,
	key: &Raw<CrossSigningKey>,
	label: &str,
	pointers: &Arc<Map>,
) -> Result<bool> {
	let stored = self
		.get_pointed_key(pointers, user_id, &|_| true)
		.await
		.present()?;

	if let Some(stored) = stored {
		return only_adds_signatures(&stored, key);
	}

	let parsed = parse_cross_signing_key(key, label)?;
	let public_key = single_public_key(parsed.keys.into_values(), label)?;

	self.is_cross_signing_key_id(user_id, &public_key)
		.map_ok(|taken| !taken)
		.await
}

/// Whether an uploaded cross-signing key only adds signatures to the stored one.
///
/// All that signatures cover must be the same, and so must each signature that
/// both carry. A stored signature the upload lacks changes nothing, since the
/// write keeps it.
fn only_adds_signatures(
	stored: &Raw<CrossSigningKey>,
	uploaded: &Raw<CrossSigningKey>,
) -> Result<bool> {
	let only_adds = signatures_if_same(stored, uploaded)?.is_some_and(|(stored, uploaded)| {
		beside_stored(&stored, &uploaded)
			.all(|(stored, uploaded)| stored.is_none_or(|stored| stored == uploaded))
	});

	Ok(only_adds)
}

/// Logs what a protected account was refused, and returns the error to answer.
///
/// `refused` names the change in the log line alone, by a key's role or another
/// short name; the client gets the same answer for each.
pub(super) fn protected_refusal(user_id: &UserId, refused: &str) -> Error {
	warn!(%user_id, refused, "Refused a cross-signing change to a protected account.");

	err!(Request(Forbidden(
		"The cross-signing keys of this account are protected by the server administrator."
	)))
}

fn parse_uploaded(
	(key, label, pointers): LabelledKey<'_>,
	is_local: bool,
) -> Result<ParsedKey<'_>> {
	let parsed = parse_cross_signing_key(key, label)?;
	let (key_id, public_key) = single_public_key(parsed.keys.into_iter(), label)?;

	if is_local && key_id.as_str().strip_prefix("ed25519:") != Some(public_key.as_str()) {
		return Err!(Request(InvalidParam("{label} key is not named by its public key.")));
	}

	Ok((key, public_key, pointers))
}

/// Refuses uploaded keys that the user's master key did not sign.
///
/// The master key is the one uploaded with them, else the one stored, and needs
/// no signature itself. A signature covers a key's JSON as it was sent.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip_all)]
async fn check_signed_by_master_key(
	&self,
	user_id: &UserId,
	master_key: Option<&Raw<CrossSigningKey>>,
	keys: [&Option<Raw<CrossSigningKey>>; 2],
) -> Result {
	if keys.iter().all(|key| key.is_none()) {
		return Ok(());
	}

	let stored = match master_key {
		| Some(_) => None,
		| None => self
			.get_master_key(user_id, &|_| false)
			.await
			.present()?,
	};

	let master_key = master_key
		.or(stored.as_ref())
		.ok_or_else(|| err!(Request(MissingParam("No master signing key is available."))))?;

	let parsed = parse_cross_signing_key(master_key, "Master")?;
	let (key_id, public_key) = single_public_key(parsed.keys.into_iter(), "Master")?;

	keys.into_iter()
		.flatten()
		.try_for_each(|key| check_key_signature(user_id, key_id.as_str(), &public_key, key))
		.map_err(|e| {
			err!(Request(InvalidSignature("A key is not signed by the master key: {e}")))
		})
}

fn check_key_signature(
	user_id: &UserId,
	key_id: &str,
	public_key: &str,
	key: &Raw<CrossSigningKey>,
) -> Result {
	let key: serde_json::Value = key.deserialize_as_unchecked()?;
	let signature = key
		.get("signatures")
		.and_then(|signatures| signatures.get(user_id.as_str()))
		.and_then(|signatures| signatures.get(key_id))
		.and_then(serde_json::Value::as_str)
		.ok_or_else(|| err!("no signature by {key_id}"))?;

	let key_id = <&SigningKeyId<AnyKeyName>>::try_from(key_id)?;
	let canonical = canonical_key(&key)?;

	verify_signature(user_id, key_id, public_key, signature, canonical.as_bytes()).map(drop)
}

/// Stores a remote user's master key, keeping the signatures our copy carries.
///
/// The row stays locked from reading our copy to writing the merged key, so a
/// signature merged meanwhile is kept, and our copy is read unfiltered, so none
/// of its signatures is dropped. Nothing is announced, since a notification
/// would prompt another key query without end.
#[implement(super::Service)]
#[tracing::instrument(
	level = "debug",
	skip(self, master_key),
	fields(
		%user_id,
	)
)]
pub async fn store_remote_master_key(
	&self,
	user_id: &UserId,
	master_key: &Raw<CrossSigningKey>,
) -> Result {
	let remote = parse_cross_signing_key(master_key, "Master")?;
	let public_key = single_public_key(remote.keys.values(), "Master")?.clone();
	let _lock = self.lock_key(user_id, &public_key).await;

	let merged = self
		.keep_signatures(user_id, &public_key, master_key)
		.await?;

	let row = (&merged, public_key.as_str(), &self.db.userid_masterkeyid);

	self.put_cross_signing_keys(user_id, once(row));

	Ok(())
}

/// Parses a cross-signing key a client or a server sent.
///
/// `label` names the key in errors.
fn parse_cross_signing_key(key: &Raw<CrossSigningKey>, label: &str) -> Result<CrossSigningKey> {
	key.deserialize()
		.map_err(|e| err!(Request(InvalidParam("{label} key is invalid: {e:?}"))))
}

/// Returns the one public key of a cross-signing key, which names its row.
///
/// A key carrying none or several is refused, and `label` names it in errors.
fn single_public_key<T>(public_keys: impl Iterator<Item = T>, label: &str) -> Result<T> {
	public_keys
		.at_most_one()
		.map_err(|_| err!(Request(InvalidParam("{label} key contained more than one key."))))?
		.ok_or_else(|| err!(Request(InvalidParam("{label} key contained no key."))))
}

/// Writes parsed cross-signing keys while their rows are locked.
///
/// A key stored before keeps the signatures it gained from others. The rows are
/// locked against signature merges and against a device created under the same
/// ID, in public key order, until the keys are written. A device
/// and a cross-signing key share a row by ID, so a local user's keys are
/// refused before any write when one names a device of theirs; a device lookup
/// that fails refuses them too.
#[implement(super::Service)]
async fn store_cross_signing_keys(&self, user_id: &UserId, keys: &[ParsedKey<'_>]) -> Result {
	let public_keys = keys
		.iter()
		.map(|(_, public_key, _)| public_key.as_str());

	let _locks = self.lock_keys(user_id, public_keys.clone()).await;

	let device_ids = public_keys.map(<&DeviceId>::from);

	if self.services.globals.user_is_local(user_id)
		&& device_ids
			.try_stream()
			.wide_and_then(|device_id| self.try_device_exists(user_id, device_id))
			.try_any(ready)
			.await?
	{
		return Err!(Request(Forbidden("Key ID in use")));
	}

	let merged: CrossSigningKeys = keys
		.iter()
		.try_stream()
		.wide_and_then(|(key, public_key, _)| self.keep_signatures(user_id, public_key, key))
		.try_collect()
		.await?;

	let rows = merged
		.iter()
		.zip(keys)
		.map(|(key, (_, public_key, pointers))| (key, public_key.as_str(), *pointers));

	self.put_cross_signing_keys(user_id, rows);

	Ok(())
}

/// Returns a cross-signing key with the signatures of the copy at its row.
///
/// A copy that cannot be read lends none. The caller holds the row's lock.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip_all)]
async fn keep_signatures(
	&self,
	user_id: &UserId,
	public_key: &str,
	key: &Raw<CrossSigningKey>,
) -> Result<Raw<CrossSigningKey>> {
	let kept = self
		.db
		.keyid_key
		.qry(&(user_id, public_key))
		.await
		.present()?
		.map(|stored| {
			stored
				.deserialized()
				.and_then(|stored| add_signatures(user_id, key, &stored))
		})
		.transpose()
		.inspect_err(|error| warn!(%user_id, %error, "Replacing an unreadable key."))
		.ok()
		.flatten()
		.unwrap_or_else(|| key.clone());

	Ok(kept)
}

/// Adds the signatures of our copy to a cross-signing key.
///
/// Where both carry one, the new key's wins for the owner's signatures and ours
/// for everyone else's. None of ours are kept if the signed fields differ, and
/// the new key's other fields stay as they were sent.
pub fn add_signatures(
	owner: &UserId,
	key: &Raw<CrossSigningKey>,
	ours: &Raw<CrossSigningKey>,
) -> Result<Raw<CrossSigningKey>> {
	let object: JsonObject = key.deserialize_as_unchecked()?;
	let our_object: JsonObject = ours.deserialize_as_unchecked()?;

	if !same_signed_part(&object, &our_object) {
		return Ok(key.clone());
	}

	let signatures = key.deserialize()?.signatures;
	let ours = ours.deserialize()?.signatures;

	let owner_signatures: Vec<Signature> = signatures
		.get(owner)
		.into_iter()
		.flatten()
		.map(|(key_id, signature)| (owner.to_owned(), key_id.clone(), signature.clone()))
		.collect();

	let merged = merge_signatures(signatures, ours);

	with_signatures(object, &merge_signatures(merged, owner_signatures))
}

/// Locks one user's cross-signing key rows, named by their public keys.
///
/// The rows are taken in one order for every caller, so writers sharing rows
/// wait for one another instead of deadlocking.
#[implement(super::Service)]
async fn lock_keys<'a, PublicKeys>(&self, user_id: &UserId, public_keys: PublicKeys) -> KeyLocks
where
	PublicKeys: Iterator<Item = &'a str> + Send,
{
	let rows =
		public_keys.map(|public_key| (user_id.to_owned(), OwnedDeviceId::from(public_key)));

	self.updating_device.lock_all(rows).await
}

/// Writes cross-signing keys at their rows and points the user at each.
///
/// Each row is keyed by user and public key, and the keys and pointers are
/// written in one transaction.
#[implement(super::Service)]
fn put_cross_signing_keys<'a, Keys>(&self, user_id: &UserId, keys: Keys)
where
	Keys: Iterator<Item = KeyWrite<'a>>,
{
	let mut txn = self.services.db.txn();

	for (key, public_key, pointers) in keys {
		let row = (user_id, public_key);

		txn.put_raw(&self.db.keyid_key, row, key.json().get().as_bytes());
		txn.raw_put(pointers, user_id, row);
	}

	txn.execute();
}

/// Merges the sender's signatures into a stored key after verifying them.
///
/// A signature the signer's and the target's roles do not allow is ignored or
/// refused, the call fails unless one is accepted, and a merge changing
/// nothing writes nothing. The read and the write hold the key's row lock, so
/// concurrent merges keep one another's signatures and never write stale
/// contents over a key replaced or removed meanwhile.
#[implement(super::Service)]
pub async fn sign_key(
	&self,
	target_id: &UserId,
	key_id: &str,
	signatures: Signatures,
	sender_id: &UserId,
) -> Result {
	let _lock = self.lock_key(target_id, key_id).await;
	let key = (target_id, key_id);

	let mut target_key: serde_json::Value = self
		.db
		.keyid_key
		.qry(&key)
		.await
		.map_err(|error| match error {
			| error if error.is_not_found() =>
				err!(Request(NotFound("Tried to sign nonexistent key"))),
			| error => error,
		})?
		.deserialized()
		.map_err(|e| err!(Database(debug_warn!("key in keyid_key is invalid: {e:?}"))))?;

	let target_role = self
		.uploaded_key_role(target_id, key_id)
		.await?
		.ok_or_else(|| err!(Request(NotFound("Unknown device"))))?;

	if !key_matches_role(&target_key, target_id, key_id, target_role) {
		return Err!(Request(NotFound("Unknown device")));
	}

	let same_user = sender_id == target_id;
	let mut canonical = None;
	let mut accepted = false;
	let mut changed = false;

	for (signature_id, signature) in signatures {
		let signature_key_id = <&SigningKeyId<AnyKeyName>>::try_from(signature_id.as_str())
			.map_err(|source| VerificationError::ParseIdentifier {
				identifier_type: "signing key ID",
				source,
			})?;

		let signer_role = self
			.uploaded_key_role(sender_id, signature_key_id.key_name().as_str())
			.await?;

		let (signer_role, write) = match signature_action(same_user, target_role, signer_role) {
			| SignatureAction::Ignore => continue,
			| SignatureAction::Reject => return Err!(Request(NotFound("Unknown device"))),
			| SignatureAction::Write(signer_role, write) => (signer_role, write),
		};

		if canonical.is_none() {
			canonical = Some(canonical_key(&target_key)?);
		}

		let canonical = canonical
			.as_deref()
			.ok_or_else(|| err!(Database("canonical key was not initialized")))?;

		let signature = self
			.verify_key_signature(
				sender_id,
				signature_key_id,
				signer_role,
				&signature,
				canonical.as_bytes(),
			)
			.map_ok(|signature| signature.encode())
			.await?;

		changed |= match write {
			| SignatureWrite::Merge =>
				insert_signatures(&mut target_key, sender_id, [(signature_id, signature)])?,
			| SignatureWrite::ReplaceSender =>
				replace_signatures(&mut target_key, sender_id, (signature_id, signature))?,
		};

		accepted = true;
	}

	if !accepted {
		return Err!(Request(NotFound("Unknown device")));
	}

	if !changed {
		return Ok(());
	}

	let key = (target_id, key_id);
	self.db.keyid_key.put(key, Json(target_key));

	if same_user {
		let change = match target_role {
			| KeyRole::Device => DeviceListChange::Device(key_id.into()),
			| _ => DeviceListChange::CrossSigning,
		};

		self.mark_device_key_update(target_id, change)
			.await;
	} else {
		let count = self.services.globals.next_count();

		self.db
			.keychangeid_userid
			.put_raw((sender_id, *count), target_id);
	}

	Ok(())
}

/// Locks one key row against its other writers.
///
/// Device and cross-signing keys share one row space keyed by user and key ID,
/// so the device lock serves both, and a device's removal and every write to
/// its keys contend on that one lock.
#[implement(super::Service)]
async fn lock_key(&self, user_id: &UserId, key_id: &str) -> DeviceLock {
	self.lock_device(user_id, key_id.into()).await
}

#[implement(super::Service)]
async fn uploaded_key_role(&self, user_id: &UserId, key_id: &str) -> Result<Option<KeyRole>> {
	let row_key = serialize_key((user_id, key_id))?;
	let device_id: &DeviceId = key_id.into();

	let (device, pointers) = join(
		self.device_exists(user_id, device_id),
		self.cross_signing_pointers(user_id, row_key.as_slice()),
	)
	.await;

	let [root, self_signing, user_signing] = pointers?;

	Ok(key_role([device, root, self_signing, user_signing]))
}

#[implement(super::Service)]
pub(super) async fn is_cross_signing_key_id(
	&self,
	user_id: &UserId,
	key_id: &str,
) -> Result<bool> {
	// Cross-signing rows share the device key row space under the bare public key.
	let row_key = serialize_key((user_id, key_id))?;

	self.cross_signing_pointers(user_id, row_key.as_slice())
		.map_ok(|pointers| pointers.contains(&true))
		.await
}

#[implement(super::Service)]
async fn cross_signing_pointers(&self, user_id: &UserId, row_key: &[u8]) -> Result<[bool; 3]> {
	try_join3(
		pointer_matches(&self.db.userid_masterkeyid, user_id, row_key),
		pointer_matches(&self.db.userid_selfsigningkeyid, user_id, row_key),
		pointer_matches(&self.db.userid_usersigningkeyid, user_id, row_key),
	)
	.map_ok(|(root, self_signing, user_signing)| [root, self_signing, user_signing])
	.await
}

#[tracing::instrument(
	level = "trace",
	skip_all,
	fields(
		user = %user_id,
	)
)]
async fn pointer_matches(map: &Arc<Map>, user_id: &UserId, row_key: &[u8]) -> Result<bool> {
	match map.get(user_id).await {
		| Ok(pointer) => Ok(&*pointer == row_key),
		| Err(error) if error.is_missing() => Ok(false),
		| Err(error) => Err(error),
	}
}

fn key_role([device, root, self_signing, user_signing]: [bool; 4]) -> Option<KeyRole> {
	match (device, root, self_signing, user_signing) {
		| (true, false, false, false) => Some(KeyRole::Device),
		| (false, true, false, false) => Some(KeyRole::CrossSigningRoot),
		| (false, false, true, false) => Some(KeyRole::SelfSigning),
		| (false, false, false, true) => Some(KeyRole::UserSigning),
		| _ => None,
	}
}

fn key_matches_role(
	key: &serde_json::Value,
	user_id: &UserId,
	key_id: &str,
	role: KeyRole,
) -> bool {
	if key
		.get("user_id")
		.and_then(serde_json::Value::as_str)
		!= Some(user_id.as_str())
	{
		return false;
	}

	match role {
		| KeyRole::Device =>
			key.get("device_id")
				.and_then(serde_json::Value::as_str)
				== Some(key_id),
		| KeyRole::CrossSigningRoot | KeyRole::SelfSigning | KeyRole::UserSigning =>
			key.get("device_id").is_none()
				&& key
					.get("keys")
					.and_then(serde_json::Value::as_object)
					.is_some_and(|keys| {
						keys.len() == 1
							&& keys
								.values()
								.any(|value| value.as_str() == Some(key_id))
					}),
	}
}

fn signature_action(
	same_user: bool,
	target: KeyRole,
	signer: Option<KeyRole>,
) -> SignatureAction {
	match (same_user, target, signer) {
		| (true, KeyRole::CrossSigningRoot, Some(KeyRole::Device)) =>
			SignatureAction::Write(KeyRole::Device, SignatureWrite::Merge),
		| (true, KeyRole::CrossSigningRoot, _) => SignatureAction::Reject,
		| (true, KeyRole::Device, Some(KeyRole::SelfSigning)) =>
			SignatureAction::Write(KeyRole::SelfSigning, SignatureWrite::Merge),
		| (false, KeyRole::CrossSigningRoot, Some(KeyRole::UserSigning)) =>
			SignatureAction::Write(KeyRole::UserSigning, SignatureWrite::ReplaceSender),
		| _ => SignatureAction::Ignore,
	}
}

fn canonical_key(key: &serde_json::Value) -> Result<String> {
	let key = to_canonical_object(key)?;

	Ok(to_canonical_json_string_for_signing(&key)?)
}

#[implement(super::Service)]
#[tracing::instrument(
	level = "trace",
	skip_all,
	fields(
		sender = %sender_id,
		signing_key_id = %key_id,
		?role,
	)
)]
async fn verify_key_signature(
	&self,
	sender_id: &UserId,
	key_id: &SigningKeyId<AnyKeyName>,
	role: KeyRole,
	signature: &str,
	canonical: &[u8],
) -> Result<Base64> {
	let signing_key: serde_json::Value = self
		.db
		.keyid_key
		.qry(&(sender_id, key_id.key_name().as_str()))
		.map_err(|error| match error {
			| error if error.is_not_found() =>
				VerificationError::NoPublicKeysForEntity(sender_id.to_string()).into(),
			| error => error,
		})
		.await?
		.deserialized()
		.map_err(|e| err!(Database(debug_warn!("key in keyid_key is invalid: {e:?}"))))?;

	if !key_matches_role(&signing_key, sender_id, key_id.key_name().as_str(), role) {
		return Err(VerificationError::NoPublicKeysForEntity(sender_id.to_string()).into());
	}

	let public_key = signing_key
		.get("keys")
		.and_then(|keys| keys.get(key_id.as_str()))
		.and_then(serde_json::Value::as_str)
		.ok_or_else(|| {
			Error::from(VerificationError::NoPublicKeysForEntity(sender_id.to_string()))
		})?;

	verify_signature(sender_id, key_id, public_key, signature, canonical)
}

fn verify_signature(
	sender_id: &UserId,
	key_id: &SigningKeyId<AnyKeyName>,
	public_key: &str,
	signature: &str,
	canonical: &[u8],
) -> Result<Base64> {
	let public_key = Base64::<Standard>::parse(public_key)
		.map_err(|_| VerificationError::NoPublicKeysForEntity(sender_id.to_string()))?;

	let signature = Base64::<Standard>::parse(signature).map_err(|source| {
		VerificationError::InvalidBase64Signature {
			path: format!("signatures.{sender_id}.{key_id}"),
			source,
		}
	})?;

	verify_canonical_json_bytes(
		&key_id.algorithm(),
		public_key.as_bytes(),
		signature.as_bytes(),
		canonical,
	)?;

	Ok(signature)
}

fn insert_signatures(
	key: &mut serde_json::Value,
	sender_id: &UserId,
	additional: impl IntoIterator<Item = (String, String)>,
) -> Result<bool> {
	let signatures = signatures_map(key)?;

	let signatures = signatures
		.entry(sender_id.to_string())
		.or_insert_with(|| serde_json::Map::new().into())
		.as_object_mut()
		.ok_or_else(|| {
			err!(Database(debug_warn!("signature data in keyid_key for a user is invalid.")))
		})?;

	let changed = additional
		.into_iter()
		.fold(false, |changed, (key_id, signature)| {
			let entry_changed = signatures
				.get(&key_id)
				.and_then(serde_json::Value::as_str)
				!= Some(&signature);

			if entry_changed {
				signatures.insert(key_id, signature.into());
			}

			changed | entry_changed
		});

	Ok(changed)
}

fn signatures_map(
	key: &mut serde_json::Value,
) -> Result<&mut serde_json::Map<String, serde_json::Value>> {
	let key = key
		.as_object_mut()
		.ok_or_else(|| err!(Database(debug_warn!("key in keyid_key is not an object."))))?;

	key.entry("signatures")
		.or_insert_with(|| serde_json::Map::new().into())
		.as_object_mut()
		.ok_or_else(|| {
			err!(Database(debug_warn!("key in keyid_key has invalid signatures field.")))
		})
}

fn replace_signatures(
	key: &mut serde_json::Value,
	sender_id: &UserId,
	(key_id, signature): (String, String),
) -> Result<bool> {
	let signatures = signatures_map(key)?;
	let replacement = serde_json::Map::from_iter([(key_id, signature.into())]);

	match signatures.get_mut(sender_id.as_str()) {
		| Some(signatures)
			if signatures
				.as_object()
				.is_some_and(|signatures| signatures == &replacement) =>
			return Ok(false),
		| Some(signatures) => *signatures = replacement.into(),
		| None => {
			signatures.insert(sender_id.to_string(), replacement.into());
		},
	}

	Ok(true)
}

#[implement(super::Service)]
#[inline]
pub fn keys_changed<'a>(
	&'a self,
	user_id: &'a UserId,
	from: u64,
	to: Option<u64>,
) -> impl Stream<Item = &UserId> + Send + 'a {
	self.keys_changed_user_or_room(user_id.as_str(), from, to)
		.map(|(user_id, ..)| user_id)
}

#[implement(super::Service)]
#[inline]
pub fn room_keys_changed<'a>(
	&'a self,
	room_id: &'a RoomId,
	from: u64,
	to: Option<u64>,
) -> impl Stream<Item = (&UserId, u64)> + Send + 'a {
	self.keys_changed_user_or_room(room_id.as_str(), from, to)
}

#[implement(super::Service)]
fn keys_changed_user_or_room<'a>(
	&'a self,
	user_or_room_id: &'a str,
	from: u64,
	to: Option<u64>,
) -> impl Stream<Item = (&UserId, u64)> + Send + 'a {
	type KeyVal<'a> = ((&'a str, u64), &'a UserId);

	let to = to.unwrap_or(u64::MAX);
	let start = (user_or_room_id, from.saturating_add(1));
	self.db
		.keychangeid_userid
		.stream_from(&start)
		.ignore_err()
		.ready_take_while(move |((prefix, count), _): &KeyVal<'_>| {
			*prefix == user_or_room_id && *count <= to
		})
		.map(|((_, count), user_id): KeyVal<'_>| (user_id, count))
}

/// Records a device-list change for a user and pushes it to interested peers.
///
/// The change is durable before any peer is contacted, and the unbounded sender
/// channels refuse only once closed, so a refused flush is a shutdown race
/// rather than a fault.
#[implement(super::Service)]
// cross-crate codegen firewall, size firewall
#[boxed]
#[tracing::instrument(
	name = "device_key_update"
	level = INFO_SPAN_LEVEL,
	skip_all,
	fields(%user_id),
)]
pub async fn mark_device_key_update<'a>(
	&'a self,
	user_id: &'a UserId,
	change: DeviceListChange<&'a DeviceId>,
) {
	let update_all_rooms = !self
		.services
		.config
		.encryption
		.device_key_update_encrypted_rooms_only;

	let all_or_is_encrypted = async |room_id: &RoomId| {
		update_all_rooms
			|| self
				.services
				.state_accessor
				.is_encrypted_room(room_id)
				.await
	};

	let local = self.services.globals.user_is_local(user_id);
	let guard = local
		.then_async(async || self.device_list_mutex.lock(user_id).await)
		.await;

	let count = self.services.globals.next_count();

	if local {
		let current = self
			.get_devicelist_version(user_id)
			.await
			.unwrap_or(0);

		let stream_id = current
			.checked_add(u64::from(!matches!(change, DeviceListChange::CrossSigning)))
			.expect("device-list stream exhausted");

		if !matches!(change, DeviceListChange::CrossSigning) {
			self.db
				.userid_devicelistversion
				.raw_put(user_id, stream_id);
		}

		let (kind, device_id) = match change {
			| DeviceListChange::Resync => (DeviceListChangeKind::Resync, ""),
			| DeviceListChange::Device(id) => (DeviceListChangeKind::Device, id.as_str()),
			| DeviceListChange::Deleted(id) => (DeviceListChangeKind::Deleted, id.as_str()),
			| DeviceListChange::CrossSigning => (DeviceListChangeKind::CrossSigning, ""),
		};

		// The value layout is (kind: u8, stream_id: u64, device_id: str).
		self.db
			.keychangeid_devicechange
			.put(*count, (u8::from(kind), stream_id, device_id));
	}

	let user_key = (user_id, *count);

	self.db
		.keychangeid_userid
		.put_raw(user_key, user_id);

	self.services
		.state_cache
		.rooms_joined(user_id)
		.filter(|room_id| all_or_is_encrypted(*room_id))
		.ready_for_each(|room_id| {
			let room_key = (room_id, *count);
			self.db
				.keychangeid_userid
				.put_raw(room_key, user_id);
		})
		.await;

	drop(guard);

	self.services
		.sending
		.send_device_list_appservices(user_id, *count)
		.await
		.log_err()
		.ok();

	// Retire this change before discovering and waking federation peers.
	drop(count);

	if !local {
		return;
	}

	// device_list_update EDUs reach remote servers only on a sender flush.
	let mut servers: Servers = self
		.services
		.state_cache
		.rooms_joined(user_id)
		.filter(|room_id| all_or_is_encrypted(*room_id))
		.map(ToOwned::to_owned)
		.broad_then(async |room_id: OwnedRoomId| {
			self.services
				.state_cache
				.remote_room_servers(&room_id)
				.map(ToOwned::to_owned)
				.collect()
				.await
		})
		.flat_map(|servers: Vec<OwnedServerName>| servers.into_iter().stream())
		.collect()
		.await;

	servers.sort_unstable();
	servers.dedup();

	self.services
		.sending
		.flush_servers(servers.iter().map(|server| &**server).stream())
		.await
		.inspect_err(|e| debug_warn!(%e, "device list flush refused"))
		.ok();
}

/// Reads the mutation recorded for a local device-list notification.
///
/// Missing records return `NotFound`; unknown kind tags request a snapshot resync.
#[implement(super::Service)]
#[tracing::instrument(level = "trace", skip(self))]
pub async fn device_list_change(&self, count: u64) -> Result<DeviceListRecord> {
	let row = self
		.db
		.keychangeid_devicechange
		.qry(&count)
		.await?;

	let (kind, stream_id, device_id): (u8, u64, &str) = deserialize_from_slice(&row)?;
	let change =
		match DeviceListChangeKind::try_from(kind).unwrap_or(DeviceListChangeKind::Resync) {
			| DeviceListChangeKind::Resync => DeviceListChange::Resync,
			| DeviceListChangeKind::Device => DeviceListChange::Device(device_id.into()),
			| DeviceListChangeKind::Deleted => DeviceListChange::Deleted(device_id.into()),
			| DeviceListChangeKind::CrossSigning => DeviceListChange::CrossSigning,
		};

	Ok(DeviceListRecord { change, stream_id })
}

impl From<DeviceListChangeKind> for u8 {
	fn from(kind: DeviceListChangeKind) -> Self {
		match kind {
			| DeviceListChangeKind::Resync => 0,
			| DeviceListChangeKind::Device => 1,
			| DeviceListChangeKind::Deleted => 2,
			| DeviceListChangeKind::CrossSigning => 3,
		}
	}
}

impl TryFrom<u8> for DeviceListChangeKind {
	type Error = ();

	fn try_from(kind: u8) -> Result<Self, Self::Error> {
		match kind {
			| 0 => Ok(Self::Resync),
			| 1 => Ok(Self::Device),
			| 2 => Ok(Self::Deleted),
			| 3 => Ok(Self::CrossSigning),
			| _ => Err(()),
		}
	}
}

/// Reads the identity keys of a device, without a name for it.
///
/// A client may have uploaded one in the unsigned part of its keys. Only a
/// server adds the name there, for whoever may see it.
#[implement(super::Service)]
pub async fn get_device_keys<'a>(
	&'a self,
	user_id: &'a UserId,
	device_id: &DeviceId,
) -> Result<Raw<DeviceKeys>> {
	let key_id = (user_id, device_id);
	self.db
		.keyid_key
		.qry(&key_id)
		.await
		.deserialized()
		.and_then(without_device_name)
}

fn without_device_name(keys: Raw<DeviceKeys>) -> Result<Raw<DeviceKeys>> {
	const NAME: &str = "device_display_name";

	let unsigned: Option<RawFields<'_>> = keys.get_field("unsigned").ok().flatten();
	let Some(unsigned) = unsigned.filter(|unsigned| unsigned.contains_key(NAME)) else {
		return Ok(keys);
	};

	let unsigned: RawFields<'_> = unsigned
		.into_iter()
		.filter(|(field, _)| field != NAME)
		.collect();

	let unsigned = to_raw_value(&unsigned)?;
	let fields: RawFields<'_> = keys.deserialize_as_unchecked()?;
	let fields: RawFields<'_> = fields
		.into_iter()
		.chain(once(("unsigned".into(), &*unsigned)))
		.collect();

	Ok(Raw::from_json(to_raw_value(&fields)?))
}

/// Reads the cross-signing key stored at one row of the key table.
///
/// `row_key` is the serialized user ID and public key naming the row, the form
/// the user's pointer rows store, never a key ID. The key comes back with its
/// owner's signatures and those `allowed_signatures` accepts, whoever asks, so
/// not even the owner learns of the others.
#[implement(super::Service)]
pub async fn get_key<F>(
	&self,
	row_key: &[u8],
	user_id: &UserId,
	allowed_signatures: &F,
) -> Result<Raw<CrossSigningKey>>
where
	F: Fn(&UserId) -> bool + Send + Sync,
{
	let key: Raw<CrossSigningKey> = self
		.db
		.keyid_key
		.get(row_key)
		.await
		.deserialized()?;

	visible_signatures(&key, user_id, allowed_signatures)
}

/// Reads a user's master key through its pointer row.
///
/// An absent pointer errs as not found, and a pointer naming a missing key as
/// a database error. Signatures narrow as in `get_key`.
#[implement(super::Service)]
pub async fn get_master_key<F>(
	&self,
	user_id: &UserId,
	allowed_signatures: &F,
) -> Result<Raw<CrossSigningKey>>
where
	F: Fn(&UserId) -> bool + Send + Sync,
{
	self.get_pointed_key(&self.db.userid_masterkeyid, user_id, allowed_signatures)
		.await
}

/// Reads a user's self-signing key through its pointer row.
///
/// An absent pointer errs as not found, and a pointer naming a missing key as
/// a database error. Signatures narrow as in `get_key`.
#[implement(super::Service)]
pub async fn get_self_signing_key<F>(
	&self,
	user_id: &UserId,
	allowed_signatures: &F,
) -> Result<Raw<CrossSigningKey>>
where
	F: Fn(&UserId) -> bool + Send + Sync,
{
	self.get_pointed_key(&self.db.userid_selfsigningkeyid, user_id, allowed_signatures)
		.await
}

/// Reads a user's user-signing key through its pointer row.
///
/// An absent pointer errs as not found, and a pointer naming a missing key as
/// a database error. The stored signatures come back whole, unlike those
/// `get_master_key` and `get_self_signing_key` return.
#[implement(super::Service)]
pub async fn get_user_signing_key(&self, user_id: &UserId) -> Result<Raw<CrossSigningKey>> {
	let row_key = self
		.db
		.userid_usersigningkeyid
		.get(user_id)
		.await?;

	self.db
		.keyid_key
		.get(&*row_key)
		.map_err(dangling)
		.await
		.deserialized()
}

/// Reads the key a user's row in `pointers` names.
///
/// An absent pointer errs as not found, and a pointer naming a missing key as
/// a database error. Signatures narrow as in `get_key`.
#[implement(super::Service)]
async fn get_pointed_key<F>(
	&self,
	pointers: &Arc<Map>,
	user_id: &UserId,
	allowed_signatures: &F,
) -> Result<Raw<CrossSigningKey>>
where
	F: Fn(&UserId) -> bool + Send + Sync,
{
	let row_key = pointers.get(user_id).await?;

	self.get_key(&row_key, user_id, allowed_signatures)
		.map_err(dangling)
		.await
}

/// Reads a missing key row behind a present pointer as damage.
///
/// The pointer says the user has the key, so its row's absence must not read
/// as a user without one: the cross-signing upload skips authentication for
/// that.
fn dangling(error: Error) -> Error {
	match error {
		| error if error.is_missing() =>
			err!(Database("A cross-signing key pointer names a missing key row.")),
		| error => error,
	}
}

/// Parses a master key, refusing a key carrying no public key or several.
///
/// Returns the key's row in the key table together with the parsed key.
pub fn parse_master_key(
	user_id: &UserId,
	master_key: &Raw<CrossSigningKey>,
) -> Result<(Vec<u8>, CrossSigningKey)> {
	let master_key = parse_cross_signing_key(master_key, "Master")?;
	let public_key = single_public_key(master_key.keys.values(), "Master")?;
	let row = serialize_to_vec((user_id, public_key))?;

	Ok((row, master_key))
}

/// Returns a key with its owner's signatures and those `allowed_signatures`
/// accepts.
///
/// The owner gets no exception, or they would learn who verified them. The
/// key's other fields stay as they are.
pub fn visible_signatures<F, T>(
	key: &Raw<T>,
	user_id: &UserId,
	allowed_signatures: &F,
) -> Result<Raw<T>>
where
	F: Fn(&UserId) -> bool + Send + Sync,
{
	let key = key.deserialize_as_unchecked()?;

	clean_signatures(key, user_id, allowed_signatures).map(|key| Raw::from_json_value(&key))
}

fn clean_signatures<F>(
	mut cross_signing_key: serde_json::Value,
	user_id: &UserId,
	allowed_signatures: &F,
) -> Result<serde_json::Value>
where
	F: Fn(&UserId) -> bool + Send + Sync,
{
	let is_shown = |signer: &str| {
		<&UserId>::try_from(signer)
			.map(|signer| signer == user_id || allowed_signatures(signer))
			.map_err(|e| err!(Database("Invalid user ID in database: {e}")))
	};

	if let Some(signatures) = cross_signing_key
		.get_mut("signatures")
		.and_then(|v| v.as_object_mut())
	{
		*signatures = take(signatures)
			.into_iter()
			.map(|(signer, signature)| Ok(is_shown(&signer)?.then_some((signer, signature))))
			.filter_map(Result::transpose)
			.collect::<Result<_>>()?;
	}

	Ok(cross_signing_key)
}

#[cfg(test)]
mod tests {
	use ruma::{
		OwnedDeviceKeyId,
		signatures::{Ed25519KeyPair, KeyPair},
		user_id,
	};

	use super::*;

	#[test]
	fn device_list_record_codec() {
		for device_id in ["DEVICE", ""] {
			let record = (1_u8, 42_u64, device_id);
			let bytes = serialize_to_vec(record).expect("serialize device change");

			assert_eq!(bytes.len(), 1 + 1 + 8 + 1 + device_id.len());
			assert_eq!(bytes[0], 1);
			assert_eq!(bytes[1], 0xFF);
			assert_eq!(&bytes[2..10], &42_u64.to_be_bytes());
			assert_eq!(bytes[10], 0xFF);
			assert_eq!(&bytes[11..], device_id.as_bytes());
			let decoded: (u8, u64, &str) =
				deserialize_from_slice(&bytes).expect("decode device change");

			assert_eq!(decoded, record);
		}
	}

	#[test]
	fn device_keys_come_without_a_name() {
		let named = serde_json::json!({"device_display_name": "Laptop", "kept": 1});
		let null = serde_json::json!({"device_display_name": null, "kept": 1});
		let unnamed = serde_json::json!({"kept": 1});
		let other = serde_json::json!("device_display_name");

		for (unsigned, expected) in
			[(&named, &unnamed), (&null, &unnamed), (&unnamed, &unnamed), (&other, &other)]
		{
			let keys =
				|unsigned| serde_json::json!({"device_id": "DEVICE", "unsigned": unsigned});

			let answer = without_device_name(Raw::from_json_value(&keys(unsigned)))
				.and_then(|keys| Ok(keys.deserialize_as_unchecked::<serde_json::Value>()?))
				.expect("device keys");

			assert_eq!(answer, keys(expected));
		}
	}

	fn signature_fixture() -> (String, String, Vec<u8>) {
		let der = Ed25519KeyPair::generate();
		let keypair = Ed25519KeyPair::from_der(&der, "DEVICE".to_owned())
			.expect("key pair should be generated");

		let key = serde_json::json!({
			"user_id": "@alice:example.com",
			"device_id": "DEVICE",
			"keys": { "ed25519:DEVICE": "public-key" },
		});

		let canonical = canonical_key(&key)
			.expect("signing JSON should serialize")
			.into_bytes();

		let signature = keypair.sign(&canonical).base64();
		let public_key = Base64::<Standard, _>::new(keypair.public_key()).encode();

		(public_key, signature, canonical)
	}

	#[test]
	fn verifies_canonical_signature_bytes() {
		let sender_id = user_id!("@alice:example.com");
		let key_id = <&SigningKeyId<AnyKeyName>>::try_from("ed25519:DEVICE")
			.expect("signature key ID should parse");

		let (public_key, signature, canonical) = signature_fixture();

		verify_signature(sender_id, key_id, &public_key, &signature, &canonical)
			.expect("signature should verify");
	}

	#[test]
	fn canonicalizes_stored_key_for_verification() {
		let sender_id = user_id!("@alice:example.com");
		let key_id = <&SigningKeyId<AnyKeyName>>::try_from("ed25519:DEVICE")
			.expect("signature key ID should parse");

		let der = Ed25519KeyPair::generate();
		let keypair = Ed25519KeyPair::from_der(&der, "DEVICE".to_owned())
			.expect("key pair should be generated");

		let mut stored_key = serde_json::json!({
			"user_id": sender_id,
			"device_id": "DEVICE",
			"keys": { "ed25519:DEVICE": "public-key" },
		});

		let canonical = canonical_key(&stored_key).expect("stored key should canonicalize");
		let signature = keypair.sign(canonical.as_bytes()).base64();
		let public_key = Base64::<Standard, _>::new(keypair.public_key()).encode();

		stored_key["signatures"] = serde_json::json!({
			"@bob:example.com": { "ed25519:BOB": "bob-signature" },
		});

		stored_key["unsigned"] = serde_json::json!({ "server_data": "ignored" });
		let canonical_with_metadata =
			canonical_key(&stored_key).expect("stored key with metadata should canonicalize");

		assert_eq!(canonical_with_metadata, canonical);
		verify_signature(
			sender_id,
			key_id,
			&public_key,
			&signature,
			canonical_with_metadata.as_bytes(),
		)
		.expect("signature over the stored key should verify");
	}

	#[test]
	fn rejects_signature_over_different_key() {
		let sender_id = user_id!("@alice:example.com");
		let key_id = <&SigningKeyId<AnyKeyName>>::try_from("ed25519:DEVICE")
			.expect("signature key ID should parse");

		let (public_key, signature, _) = signature_fixture();

		let error = verify_signature(sender_id, key_id, &public_key, &signature, b"{}")
			.expect_err("signature over another object should fail");

		assert!(matches!(error, Error::Signatures(_)));
	}

	#[test]
	fn rejects_malformed_signature_base64() {
		let sender_id = user_id!("@alice:example.com");
		let key_id = <&SigningKeyId<AnyKeyName>>::try_from("ed25519:DEVICE")
			.expect("signature key ID should parse");

		let (public_key, _, canonical) = signature_fixture();

		let error = verify_signature(sender_id, key_id, &public_key, "not base64?", &canonical)
			.expect_err("malformed signature base64 should fail");

		assert!(matches!(
			error,
			Error::Signatures(VerificationError::InvalidBase64Signature { .. })
		));
	}

	#[test]
	fn classifies_only_unambiguous_key_roles() {
		for mask in 0_u8..16 {
			let matches = [mask & 1 != 0, mask & 2 != 0, mask & 4 != 0, mask & 8 != 0];
			let expected = match mask {
				| 1 => Some(KeyRole::Device),
				| 2 => Some(KeyRole::CrossSigningRoot),
				| 4 => Some(KeyRole::SelfSigning),
				| 8 => Some(KeyRole::UserSigning),
				| _ => None,
			};

			assert_eq!(key_role(matches), expected, "role mask {mask:04b}");
		}
	}

	#[test]
	fn binds_key_roles_to_owner_and_row_shape() {
		let user_id = user_id!("@alice:example.com");
		let device = serde_json::json!({
			"user_id": user_id,
			"device_id": "DEVICE",
			"keys": { "ed25519:DEVICE": "device-public-key" },
		});

		let cross_signing = serde_json::json!({
			"user_id": user_id,
			"usage": ["untrusted-value"],
			"keys": { "ed25519:ROOT": "root-public-key" },
		});

		let multiple_keys = serde_json::json!({
			"user_id": user_id,
			"keys": {
				"ed25519:ROOT": "root-public-key",
				"ed25519:OTHER": "other-public-key",
			},
		});

		assert!(key_matches_role(&device, user_id, "DEVICE", KeyRole::Device));
		assert!(!key_matches_role(&device, user_id, "DEVICE", KeyRole::CrossSigningRoot));
		assert!(key_matches_role(
			&cross_signing,
			user_id,
			"root-public-key",
			KeyRole::CrossSigningRoot
		));
		assert!(!key_matches_role(
			&multiple_keys,
			user_id,
			"root-public-key",
			KeyRole::CrossSigningRoot
		));
		assert!(!key_matches_role(
			&cross_signing,
			user_id,
			"different-public-key",
			KeyRole::CrossSigningRoot
		));

		assert!(!key_matches_role(
			&cross_signing,
			user_id!("@bob:example.com"),
			"root-public-key",
			KeyRole::CrossSigningRoot
		));
	}

	#[test]
	fn accepts_only_supported_signature_scopes() {
		let roles = [
			KeyRole::Device,
			KeyRole::CrossSigningRoot,
			KeyRole::SelfSigning,
			KeyRole::UserSigning,
		];
		let cases = [false, true].into_iter().flat_map(|same_user| {
			roles.into_iter().flat_map(move |target| {
				roles
					.into_iter()
					.map(Some)
					.chain([None])
					.map(move |signer| (same_user, target, signer))
			})
		});

		for (same_user, target, signer) in cases {
			let expected = match (same_user, target, signer) {
				| (true, KeyRole::CrossSigningRoot, Some(KeyRole::Device)) =>
					SignatureAction::Write(KeyRole::Device, SignatureWrite::Merge),
				| (true, KeyRole::CrossSigningRoot, _) => SignatureAction::Reject,
				| (true, KeyRole::Device, Some(KeyRole::SelfSigning)) =>
					SignatureAction::Write(KeyRole::SelfSigning, SignatureWrite::Merge),
				| (false, KeyRole::CrossSigningRoot, Some(KeyRole::UserSigning)) =>
					SignatureAction::Write(KeyRole::UserSigning, SignatureWrite::ReplaceSender),
				| _ => SignatureAction::Ignore,
			};

			assert_eq!(
				signature_action(same_user, target, signer),
				expected,
				"same_user={same_user}, target={target:?}, signer={signer:?}"
			);
		}
	}

	#[test]
	fn replacing_signatures_bounds_key_rotation_history() {
		let sender_id = user_id!("@alice:example.com");
		let mut key = serde_json::json!({
			"signatures": {
				"@alice:example.com": { "ed25519:OLD": "old-signature" },
				"@bob:example.com": { "ed25519:BOB": "bob-signature" },
			},
		});

		let changed = replace_signatures(
			&mut key,
			sender_id,
			("ed25519:NEW".to_owned(), "new-signature".to_owned()),
		)
		.expect("signature replacement should succeed");

		assert!(changed);

		let changed = replace_signatures(
			&mut key,
			sender_id,
			("ed25519:NEW".to_owned(), "new-signature".to_owned()),
		)
		.expect("idempotent signature replacement should succeed");

		assert!(!changed);

		let sender_signatures = key["signatures"][sender_id.as_str()]
			.as_object()
			.expect("sender signatures should remain an object");

		assert_eq!(sender_signatures.len(), 1);
		assert_eq!(sender_signatures["ed25519:NEW"], "new-signature");
		assert_eq!(key["signatures"]["@bob:example.com"]["ed25519:BOB"], "bob-signature");
	}

	#[test]
	fn insert_signatures_creates_missing_map() {
		let sender_id = user_id!("@alice:example.com");
		let mut key = serde_json::json!({
			"user_id": sender_id,
			"keys": { "ed25519:ALICE": "ALICE" },
		});
		let signatures = [("ed25519:ALICE".to_owned(), "alice-signature".to_owned())];

		let changed = insert_signatures(&mut key, sender_id, signatures)
			.expect("signature insertion should succeed");

		assert!(changed);

		let signatures = [("ed25519:ALICE".to_owned(), "alice-signature".to_owned())];
		let changed = insert_signatures(&mut key, sender_id, signatures)
			.expect("idempotent signature insertion should succeed");

		assert!(!changed);

		assert_eq!(key["signatures"][sender_id.as_str()]["ed25519:ALICE"], "alice-signature");
	}

	#[test]
	fn insert_signatures_preserves_existing_signers() {
		let sender_id = user_id!("@alice:example.com");
		let mut key = serde_json::json!({
			"user_id": sender_id,
			"keys": { "ed25519:ROOT": "root-public-key" },
			"signatures": {
				"@alice:example.com": { "ed25519:OLD": "old-signature" },
				"@bob:example.com": { "ed25519:BOB": "bob-signature" },
			},
		});
		let signatures = [
			("ed25519:ALICE1".to_owned(), "alice-signature-1".to_owned()),
			("ed25519:ALICE2".to_owned(), "alice-signature-2".to_owned()),
		];

		let changed = insert_signatures(&mut key, sender_id, signatures)
			.expect("signature insertion should succeed");

		assert!(changed);

		let expected = serde_json::json!({
			"user_id": sender_id,
			"keys": { "ed25519:ROOT": "root-public-key" },
			"signatures": {
				"@alice:example.com": {
					"ed25519:OLD": "old-signature",
					"ed25519:ALICE1": "alice-signature-1",
					"ed25519:ALICE2": "alice-signature-2",
				},
				"@bob:example.com": { "ed25519:BOB": "bob-signature" },
			},
		});

		assert_eq!(key, expected);
	}

	#[test]
	fn device_key_id_with_long_multibyte_algorithm_parses() {
		let key_id = long_multibyte_key_id();
		let device_key_id: OwnedDeviceKeyId = key_id
			.parse()
			.expect("device key ID should parse");

		assert_eq!(device_key_id.algorithm().as_str(), long_multibyte_algorithm());
		assert_eq!(device_key_id.key_name().as_str(), "AAAA");

		let keys = serde_json::json!({ &key_id: "public-key" }).to_string();
		let keys: BTreeMap<OwnedDeviceKeyId, String> =
			serde_json::from_str(&keys).expect("device key ID map key should deserialize");

		assert!(keys.contains_key(&device_key_id));
	}

	#[test]
	fn master_key_with_long_multibyte_key_id_parses() {
		let user_id = user_id!("@alice:example.com");
		let key_id = long_multibyte_key_id();
		let master_key = serde_json::json!({
			"user_id": user_id,
			"usage": ["master"],
			"keys": { &key_id: "public-key" },
		});

		let master_key: Raw<CrossSigningKey> = serde_json::from_str(&master_key.to_string())
			.expect("master key should be valid JSON");

		let (storage_key, master_key) =
			parse_master_key(user_id, &master_key).expect("master key should parse");

		let (parsed_key_id, _) = master_key
			.keys
			.first_key_value()
			.expect("master key should keep its key");

		assert_eq!(parsed_key_id.as_str(), key_id);
		assert!(storage_key.ends_with(b"public-key"));
	}

	fn long_multibyte_key_id() -> String { format!("{}:AAAA", long_multibyte_algorithm()) }

	// 129 two-byte characters make a 258-byte algorithm.
	fn long_multibyte_algorithm() -> String { "é".repeat(129) }

	#[test]
	fn empty_one_time_key_counts_include_signed_zero() {
		let counts = complete_one_time_key_counts(BTreeMap::new());

		assert_eq!(counts.len(), 1);
		assert_eq!(counts.get(&OneTimeKeyAlgorithm::SignedCurve25519), Some(&UInt::from(0_u32)));
	}

	#[test]
	fn existing_one_time_key_counts_are_preserved() {
		let mut counts = BTreeMap::new();
		counts.insert(OneTimeKeyAlgorithm::from("curve25519"), UInt::from(11_u32));
		counts.insert(OneTimeKeyAlgorithm::SignedCurve25519, UInt::from(17_u32));

		let counts = complete_one_time_key_counts(counts);

		assert_eq!(
			counts.get(&OneTimeKeyAlgorithm::from("curve25519")),
			Some(&UInt::from(11_u32))
		);
		assert_eq!(counts.get(&OneTimeKeyAlgorithm::SignedCurve25519), Some(&UInt::from(17_u32)));
	}
}
