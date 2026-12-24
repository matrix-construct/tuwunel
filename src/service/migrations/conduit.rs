use std::{
	iter::from_fn,
	path::{Path, PathBuf},
	sync::Arc,
	time::Duration,
};

use bytes::Bytes;
use futures::{Stream, StreamExt, TryStreamExt};
use object_store::Error as ObjectStoreError;
use ruma::{
	CanonicalJsonObject, CanonicalJsonValue, Mxc, OwnedUserId, RoomId, ServerName, UserId,
};
use tokio::time::sleep;
use tuwunel_core::{
	Err, Error, Result, debug_warn, err, error, info,
	itertools::Itertools,
	result::NotFound,
	utils::{
		ReadyExt, TryReadyExt,
		content_disposition::make_content_disposition,
		stream::{TryBroadbandExt, TryIgnore},
	},
	warn,
};
use tuwunel_database::{Map, SEP};

use super::tally::{Outcome, Tally};
use crate::{
	Services,
	integrity::pdu_room_ids::{Finding, classify, outliers, timeline},
	storage::Provider,
};

/// Selects the source of a Conduit database's original media files.
///
/// The local filesystem is the default. For Conduit media backed by S3,
/// `media.import.conduit.source_provider` names the source object store.
enum MediaSource {
	Filesystem(PathBuf),
	Provider(Arc<Provider>),
}

/// Where every entry's original and owner are looked up.
struct Origin<'a> {
	owners: Option<&'a Arc<Map>>,
	source: MediaSource,
	depth: u8,
	length: u8,
}

/// What became of one `servernamemediaid_metadata` entry.
///
/// Only a missing original can still turn up at a later boot, so only that end
/// holds the import back.
enum Import {
	/// The original was stored.
	Stored,

	/// The source holds no readable original where the settings place it.
	Missing,

	/// The entry does not parse, so no setting can find its original.
	Malformed,

	/// A moderator blocked the media in Conduit.
	Blocked,
}

#[derive(Default)]
struct Imports {
	stored: usize,
	missing: usize,
	malformed: usize,
	blocked: usize,
}

/// One parsed `servernamemediaid_metadata` entry, borrowing the raw key/value.
struct ConduitMediaEntry<'a> {
	server_name: &'a ServerName,
	media_id: &'a str,
	sha256: &'a [u8],
	filename: Option<&'a str>,
	content_type: Option<&'a str>,
}

/// Resolves the configured Conduit media source. A named provider must already
/// be defined under `[storage_provider]`; its absence is an operator error that
/// aborts the import rather than silently dropping every file.
fn media_source(services: &Services) -> Result<MediaSource> {
	let config = &services.server.config;

	match config
		.media
		.import
		.conduit
		.source_provider
		.as_deref()
	{
		| Some(name) => services
			.storage
			.provider(name)
			.map(|provider| MediaSource::Provider(provider.clone())),
		| None => {
			let media_dir = config
				.media
				.import
				.conduit
				.source_path
				.clone()
				.unwrap_or_else(|| config.database_path.join("media"));

			Ok(MediaSource::Filesystem(media_dir))
		},
	}
}

/// Attempts to read each original from a source storage provider before the
/// import gives up: one initial try plus one retry. The object store performs
/// its own internal retries under each attempt, so a transient provider blip
/// rarely reaches this outer limit.
const PROVIDER_READ_ATTEMPTS: u32 = 2;

/// Pause between provider read retries, giving a transient fault time to clear.
const PROVIDER_READ_RETRY_DELAY: Duration = Duration::from_secs(2);

/// Imports the original media files of a Conduit database, re-uploading each
/// `servernamemediaid_metadata` entry through `media.create`.
///
/// Returns `false` if at least one original was missing and none was stored, as
/// with a wrong path or layout. The next boot then tries again with its own
/// settings.
///
/// Malformed entries, unreadable filesystem files, missing provider objects,
/// and moderator-blocked media are skipped. Persistent source-provider faults,
/// blocklist read errors, and destination creation failures abort without
/// setting the completion marker; a restart safely overwrites deterministic
/// partial metadata and provider objects.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn migrate_conduit_media(
	services: &Services,
	metadata: &Arc<Map>,
) -> Result<bool> {
	let db = &services.db;
	let config = &services.server.config;

	let owners = db.open_cf("servernamemediaid_userlocalpart")?;

	let blocklist = db.open_cf("blocked_servername_mediaid")?;
	let blocklist = blocklist.as_ref();

	let origin = Origin {
		owners: owners.as_ref(),
		source: media_source(services)?,
		depth: config.media.import.conduit.directory_depth,
		length: config.media.import.conduit.directory_length,
	};

	warn!("Importing Conduit media originals into tuwunel's key-addressed store...");

	let cork = db.cork_and_sync();
	let Imports {
		stored: imported,
		missing,
		malformed,
		blocked,
	} = metadata
		.raw_stream()
		.ignore_err()
		.map(Ok::<_, Error>)
		.try_fold(Imports::default(), async |imports, (key, value)| {
			if conduit_media_blocked(blocklist, key).await? {
				return Ok(imports.record(&Import::Blocked));
			}

			import_conduit_original(services, &origin, key, value)
				.await
				.map(|import| imports.record(&import))
		})
		.await?;

	drop(cork);

	if blocked > 0 {
		warn!(%blocked, "Skipped Conduit media blocked by a moderator; not imported");
	}

	if imported == 0 && missing > 0 {
		let source = match &origin.source {
			| MediaSource::Filesystem(media_dir) => media_dir.to_string_lossy(),
			| MediaSource::Provider(provider) => provider.name.as_str().into(),
		};

		warn!(
			%source,
			directory_depth = origin.depth,
			directory_length = origin.length,
			%missing,
			"None of the Conduit media originals was found, so none was imported. Correct the \
			 settings in [global.media.import.conduit]; the next start tries again."
		);

		return Ok(false);
	}

	let skipped = missing.saturating_add(malformed);

	if skipped > 0 {
		warn!(%imported, %skipped, "Imported Conduit media originals; some files were skipped");
	} else {
		info!(%imported, "Imported Conduit media originals");
	}

	Ok(true)
}

impl Imports {
	fn record(mut self, import: &Import) -> Self {
		let count = match import {
			| Import::Stored => &mut self.stored,
			| Import::Missing => &mut self.missing,
			| Import::Malformed => &mut self.malformed,
			| Import::Blocked => &mut self.blocked,
		};

		*count = count.saturating_add(1);
		self
	}
}

/// Imports one `servernamemediaid_metadata` entry and reports what became of
/// it.
///
/// An entry that does not parse is malformed whatever the settings are, while a
/// missing original may be found by the next boot's. Destination creation
/// errors propagate so the caller can withhold the completion marker.
async fn import_conduit_original(
	services: &Services,
	Origin { owners, source, depth, length }: &Origin<'_>,
	key: &[u8],
	value: &[u8],
) -> Result<Import> {
	let entry = match parse_conduit_media_entry(key, value) {
		| Ok(entry) => entry,
		| Err(e) => {
			debug_warn!(error = %e, "skipping unimportable Conduit media entry");
			return Ok(Import::Malformed);
		},
	};

	let Some(file) = read_conduit_original(source, *depth, *length, entry.sha256).await? else {
		return Ok(Import::Missing);
	};

	let content_disposition = make_content_disposition(None, entry.content_type, entry.filename);
	let owner = conduit_media_owner(*owners, key, entry.server_name).await;
	let mxc = Mxc {
		server_name: entry.server_name,
		media_id: entry.media_id,
	};

	services
		.media
		.create(&mxc, owner.as_deref(), Some(&content_disposition), entry.content_type, &file)
		.await?;

	Ok(Import::Stored)
}

/// Parses a `servernamemediaid_metadata` entry: the key is
/// `servername 0xff media_id`, the value is the digest, filename and
/// content type.
fn parse_conduit_media_entry<'a>(
	key: &'a [u8],
	value: &'a [u8],
) -> Result<ConduitMediaEntry<'a>> {
	let Some(sep) = key.iter().position(|&byte| byte == SEP) else {
		return Err!(Database("Conduit media key has no server-name separator"));
	};
	let server_name = <&ServerName>::try_from(str::from_utf8(&key[..sep])?)
		.map_err(|_| err!(Database("Conduit media key has an invalid server name")))?;

	let media_id = str::from_utf8(&key[sep.saturating_add(1)..])?;

	let (sha256, filename, content_type) = parse_conduit_media_value(value)?;

	Ok(ConduitMediaEntry {
		server_name,
		media_id,
		sha256,
		filename,
		content_type,
	})
}

/// Reads one Conduit original, named by its content digest, from the configured
/// media source. A filesystem file that cannot be read is reported as `None`
/// (skipped, like a dangling metadata row). A source storage provider is
/// retried on a transient fault; a persistent one returns `Err` so the import
/// aborts instead of dropping reachable media.
async fn read_conduit_original(
	source: &MediaSource,
	depth: u8,
	length: u8,
	sha256: &[u8],
) -> Result<Option<Bytes>> {
	let sha256_hex = sha256_hex(sha256);
	match source {
		| MediaSource::Filesystem(media_dir) => {
			let path = conduit_media_path(media_dir, depth, length, &sha256_hex);
			match tokio::fs::read(&path).await {
				| Ok(file) => Ok(Some(file.into())),
				| Err(e) => {
					debug_warn!(?path, error = %e, "skipping unreadable Conduit media file");
					Ok(None)
				},
			}
		},
		| MediaSource::Provider(provider) =>
			read_provider_original(provider, &conduit_media_key(depth, length, &sha256_hex)).await,
	}
}

/// Reads one original from the source storage provider. An absent object is
/// skipped (`Ok(None)`) like a dangling filesystem row; a transient fault is
/// retried up to `PROVIDER_READ_ATTEMPTS` times, and a persistent one aborts
/// the import with an `Err`.
async fn read_provider_original(provider: &Arc<Provider>, key: &str) -> Result<Option<Bytes>> {
	let mut attempt = 0_u32;
	loop {
		attempt = attempt.saturating_add(1);
		match provider.get(key).await {
			| Ok(file) => return Ok(Some(file)),
			| Err(e) if is_missing_object(&e) => {
				debug_warn!(%key, error = %e, "skipping missing Conduit media object");
				return Ok(None);
			},
			| Err(e) if attempt >= PROVIDER_READ_ATTEMPTS => {
				error!(
					%key,
					attempts = PROVIDER_READ_ATTEMPTS,
					error = %e,
					"Aborting the Conduit media import: source storage provider unreachable. No \
					 media has been imported in a way that needs cleanup; once the provider is \
					 reachable, restart tuwunel to resume the import from the beginning."
				);
				return Err(e);
			},
			| Err(e) => {
				warn!(%key, attempt, error = %e, "Reading Conduit media object failed; retrying");
				sleep(PROVIDER_READ_RETRY_DELAY).await;
			},
		}
	}
}

/// Whether a provider read failed because the object is absent (a 404 or a
/// dangling metadata row), which is skipped rather than retried. tuwunel's
/// `Error::is_not_found` does not cover the object-store variant, so match it
/// directly.
fn is_missing_object(error: &Error) -> bool {
	matches!(error, Error::ObjectStore(ObjectStoreError::NotFound { .. }))
}

/// Splits a `servernamemediaid_metadata` value into its digest, filename, and
/// content type. The value is `sha256(32) | filename | 0xff | content_type`
/// with an optional trailing `0xff` that Conduit's media-auth migration appends
/// to flag unauthenticated access; that flag is ignored.
fn parse_conduit_media_value(value: &[u8]) -> Result<(&[u8], Option<&str>, Option<&str>)> {
	let (sha256, rest) = value
		.split_at_checked(32)
		.ok_or_else(|| err!(Database("Conduit media value shorter than a SHA-256 digest")))?;

	// Take filename and content_type, ignoring the optional trailing 0xff flag.
	let mut parts = rest.split(|&byte| byte == SEP);
	let filename = parts.next().unwrap_or_default();
	let Some(content_type) = parts.next() else {
		return Err!(Database("Conduit media value has no content-type separator"));
	};
	let filename = str::from_utf8(filename)?;
	let content_type = str::from_utf8(content_type)?;
	let filename = (!filename.is_empty()).then_some(filename);
	let content_type = (!content_type.is_empty()).then_some(content_type);

	Ok((sha256, filename, content_type))
}

/// The local owner of a Conduit media entry from
/// `servernamemediaid_userlocalpart`; `None` for remote media, which has no
/// such entry.
async fn conduit_media_owner(
	owners: Option<&Arc<Map>>,
	key: &[u8],
	server_name: &ServerName,
) -> Option<OwnedUserId> {
	let localpart = owners?.get(key).await.ok()?;

	UserId::parse_with_server_name(str::from_utf8(&localpart).ok()?, server_name).ok()
}

/// Whether a Conduit media entry was blocked by a moderator. Conduit keeps the
/// file and refuses it only at read time (`blocked_servername_mediaid`);
/// tuwunel has no per-media blocklist, so importing a blocked original would
/// serve it again. The blocklist key is `server_name 0xff media_id`, the same
/// bytes as the `servernamemediaid_metadata` key, so the entry's raw key probes
/// it directly. Only a clean miss imports; a hard read error aborts the import
/// (like an unreachable source) rather than silently re-serving blocked media.
async fn conduit_media_blocked(blocklist: Option<&Arc<Map>>, key: &[u8]) -> Result<bool> {
	let Some(blocklist) = blocklist else {
		return Ok(false);
	};

	match blocklist.exists(key).await {
		| Ok(()) => Ok(true),
		| Err(e) if e.is_not_found() => Ok(false),
		| Err(e) => Err(e),
	}
}

/// Reconstructs the on-disk path of a Conduit content-addressed media file from
/// the lowercase SHA-256 hex digest naming it, matching Conduit's
/// `split_media_path`: `media_dir` joined with the digest's shard segments.
fn conduit_media_path(media_dir: &Path, depth: u8, length: u8, sha256_hex: &str) -> PathBuf {
	let mut path = media_dir.to_path_buf();
	path.extend(conduit_shards(depth, length, sha256_hex));
	path
}

/// The object-store key of a Conduit content-addressed media object, the same
/// shard segments as `conduit_media_path` joined by `/`. The source provider's
/// `base_path` supplies any bucket prefix (Conduit's `media.path`).
fn conduit_media_key(depth: u8, length: u8, sha256_hex: &str) -> String {
	conduit_shards(depth, length, sha256_hex).join("/")
}

/// Splits a lowercase SHA-256 hex digest into Conduit's shard segments: `depth`
/// segments of `length` characters then the remainder, or the whole digest when
/// `depth` is zero (a flat layout). `config::check` bounds `depth * length`
/// below the digest length so the segments never overrun it.
fn conduit_shards(depth: u8, length: u8, sha256_hex: &str) -> impl Iterator<Item = &str> {
	let mut rest = Some(sha256_hex);
	let mut remaining = depth;
	from_fn(move || {
		let current = rest?;
		if remaining == 0 {
			rest = None;
			return Some(current);
		}

		remaining = remaining.saturating_sub(1);
		match current.split_at_checked(length.into()) {
			| Some((segment, next)) => {
				rest = Some(next);
				Some(segment)
			},
			| None => {
				rest = None;
				Some(current)
			},
		}
	})
}

/// Lowercase hex digest, matching the names Conduit gives its media files.
fn sha256_hex(digest: &[u8]) -> String {
	const HEX: &[u8; 16] = b"0123456789abcdef";

	let mut out = String::with_capacity(digest.len().saturating_mul(2));
	for &byte in digest {
		out.push(char::from(HEX[usize::from(byte >> 4)]));
		out.push(char::from(HEX[usize::from(byte & 0x0F)]));
	}

	out
}

/// Writes its room into each stored event lacking its `room_id`.
///
/// Runs once on every database, where a native one finds nothing: only a room
/// version 12 create event imported from Conduit omits the field. The timeline is
/// walked, then the outliers, and an event whose room nothing names is left as
/// it is and counted.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn migrate_pdus(services: &Services) -> Result {
	let db = &services.db;
	let progress = &services.server.progress;

	info!("Ensuring stored PDUs carry their room_id field...");
	let cork = db.cork_and_sync();

	progress.enter("timeline rows");
	let tally = repair_all(services, timeline(services), Tally::default()).await?;

	progress.enter("outlier rows");
	let tally = repair_all(services, outliers(services), tally).await?;

	drop(cork);

	if tally.skipped > 0 {
		warn!(
			fixed = %tally.repaired,
			skipped = %tally.skipped,
			stale = %tally.stale,
			"Injected room_id into stored PDUs; some were skipped"
		);
	} else {
		info!(fixed = %tally.repaired, stale = %tally.stale, "Ensured stored PDUs carry room_id");
	}

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn repair_all<S>(services: &Services, findings: S, tally: Tally) -> Result<Tally>
where
	S: Stream<Item = Result<Finding>> + Send,
{
	// Each finding names its own row, so the repairs cannot interfere.
	findings
		.broad_and_then(async |finding| repair(services, &finding).await)
		.ready_try_fold(tally, |tally, outcome| Ok(tally.record(outcome)))
		.await
}

/// Writes the room into the event a finding names, as it stands now.
///
/// The row is read again and classified as the check does, taking a timeline
/// event's room from the finding, since the short id leading its key never
/// changes. An event whose room is unknown or that cannot be parsed is skipped,
/// and one changed or removed since the scan is counted stale.
#[tracing::instrument(level = "debug", skip_all)]
async fn repair(services: &Services, finding: &Finding) -> Result<Outcome> {
	let Finding::Missing { column, key, room_id, .. } = finding else {
		debug_warn!(%finding, "skipping unreconcilable Conduit PDU");

		return Ok(Outcome::Skipped);
	};

	let map = &services.db[column.name()];
	let current = map.get(key).await.optional()?;
	let outcome = match current
		.as_deref()
		.and_then(|value| classify(*column, key, value, || Some(room_id.clone())))
	{
		| Some(Finding::Missing { key, room_id, pdu, .. }) => write(map, &key, pdu, &room_id),
		| _ => Outcome::Stale,
	};

	Ok(outcome)
}

/// Writes an event back with its room.
///
/// An event whose rooted form fails to serialize is skipped.
fn write(map: &Map, key: &[u8], pdu: CanonicalJsonObject, room_id: &RoomId) -> Outcome {
	match serde_json::to_vec(&rooted(pdu, room_id)) {
		| Ok(bytes) => {
			map.insert(key, bytes);

			Outcome::Repaired
		},
		| Err(error) => {
			debug_warn!(%error, "skipping unreconcilable Conduit PDU");

			Outcome::Skipped
		},
	}
}

fn rooted(mut pdu: CanonicalJsonObject, room_id: &RoomId) -> CanonicalJsonObject {
	pdu.insert("room_id".into(), CanonicalJsonValue::String(room_id.as_str().into()));
	pdu
}

/// Imports Conduit's pending knocks. Conduit names the columns
/// `roomuserid_knockcount` / `userroomid_knockstate`; tuwunel renamed them to
/// `*knocked*` but kept the byte layout (`room_id 0xff user_id` -> u64 count;
/// `user_id 0xff room_id` -> JSON stripped state), so each row copies verbatim.
/// Imported once: tuwunel clears a knock on the user's join or leave, so a
/// re-import would resurrect a knock the user has already resolved.
pub(super) async fn migrate_conduit_knocks(services: &Services) -> Result {
	let knocks = copy_cf(services, "roomuserid_knockcount", "roomuserid_knockedcount").await?;
	copy_cf(services, "userroomid_knockstate", "userroomid_knockedstate").await?;

	if knocks > 0 {
		warn!(%knocks, "Imported Conduit knocks");
	}

	Ok(())
}

/// Copies every row of one column verbatim into another.
///
/// The two columns share the byte layout of their keys and values, so neither
/// needs reserializing. Returns how many rows were copied.
async fn copy_cf(
	services: &Services,
	source_name: &'static str,
	target_name: &'static str,
) -> Result<usize> {
	let db = &services.db;
	let Some(source) = db.open_cf(source_name)? else {
		return Ok(0);
	};

	let target = &db[target_name];
	let cork = db.cork_and_sync();
	let copied = source
		.raw_stream()
		.ignore_err()
		.ready_fold(0_usize, |copied, (key, value)| {
			target.insert(key, value);
			copied.saturating_add(1)
		})
		.await;

	drop(cork);

	Ok(copied)
}

#[cfg(test)]
mod tests {
	use std::path::Path;

	use super::{conduit_media_key, conduit_media_path, parse_conduit_media_value, sha256_hex};

	#[test]
	fn media_path_deep_matches_conduit_default() {
		// Conduit default Deep { length: 2, depth: 2 }: two 2-char segments of the
		// 64-char digest, then the remaining 60 characters.
		let hex = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
		let path = conduit_media_path(Path::new("/db/media"), 2, 2, hex);

		assert_eq!(
			path,
			Path::new(
				"/db/media/01/23/456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
			)
		);
	}

	#[test]
	fn conduit_media_path_flat_is_unsharded() {
		let path = conduit_media_path(Path::new("/db/media"), 0, 2, "abcdef");

		assert_eq!(path, Path::new("/db/media/abcdef"));
	}

	#[test]
	fn conduit_media_key_deep_joins_shards_with_slash() {
		// The object key carries no media_dir; the source provider's base_path
		// supplies any prefix. Same shard segments as the Deep on-disk path.
		let hex = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
		let key = conduit_media_key(2, 2, hex);

		assert_eq!(key, "01/23/456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef");
	}

	#[test]
	fn conduit_media_key_flat_is_bare_digest() {
		assert_eq!(conduit_media_key(0, 2, "abcdef"), "abcdef");
	}

	#[test]
	fn sha256_hex_encodes_lowercase_padded() {
		assert_eq!(sha256_hex(&[0x00, 0x0F, 0xFF, 0xA5]), "000fffa5");
	}

	#[test]
	fn conduit_media_value_ignores_unauthenticated_flag() {
		// Conduit's media-auth migration appends a trailing 0xff after content_type.
		let mut value = vec![7_u8; 32];
		value.extend_from_slice(b"pic.png");
		value.push(0xFF);
		value.extend_from_slice(b"image/png");
		value.push(0xFF);

		let (sha256, filename, content_type) = parse_conduit_media_value(&value).unwrap();

		assert_eq!(sha256, [7_u8; 32].as_slice());
		assert_eq!(filename, Some("pic.png"));
		assert_eq!(content_type, Some("image/png"));
	}

	#[test]
	fn conduit_media_value_empty_filename_is_none() {
		let mut value = vec![0_u8; 32];
		value.push(0xFF);
		value.extend_from_slice(b"image/png");

		let (_, filename, content_type) = parse_conduit_media_value(&value).unwrap();

		assert_eq!(filename, None);
		assert_eq!(content_type, Some("image/png"));
	}
}
