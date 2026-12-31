//! One-time database migrations.
//!
//! A fresh database is stamped current and a legacy database is walked
//! through the named migrations, once the version and server name gates
//! decide it is safe to touch. Each step stamps a marker once it has run, and
//! removing the marker of a step safe to run twice schedules it for the next
//! start.

use std::{cmp::Ordering, iter::once, time::Duration};

use futures::{FutureExt, StreamExt, TryStreamExt};
use ruma::{OwnedUserId, RoomId, ServerName, UserId};
use tokio::time::sleep;
use tuwunel_core::{
	Err, Result, err, format_small_string, info,
	result::NotFound,
	smallstr::SmallString,
	smallvec::SmallVec,
	utils::{BoolExt, IterStream, ReadyExt, TryReadyExt, u64_from_bytes},
	warn,
};
use tuwunel_database::deserialize_from_slice;

#[cfg(test)]
use self::markers::{Storage, storage as marker_storage};
use self::{
	Rerun::{Clear, Refuse},
	account_status::migrate_account_status,
	clear_servername_status::clear_servername_status,
	clear_state_local_error_memos::clear_state_local_error_memos,
	conduit::migrate_pdus,
	email_bindings::migrate_email_bindings,
	fix_bad_double_separator_in_state_cache::fix_bad_double_separator_in_state_cache,
	fix_hashed_sentinel_passwords::fix_hashed_sentinel_passwords,
	fix_readreceiptid_readreceipt_duplicates::fix_readreceiptid_readreceipt_duplicates,
	fix_referencedevents_missing_sep::fix_referencedevents_missing_sep,
	import_conduit_knocks::import_conduit_knocks,
	import_conduit_profiles::migrate as import_conduit_profiles,
	injectivity::{fix as fix_injectivity, mark_clean as mark_clean_injectivity},
	manifold::has_row,
	markers::{
		Marker, check_unknown as check_unknown_markers, loose_present, present as stamped,
		remove as remove_marker, remove_each as remove_markers, stamp as stamp_marker,
	},
	migrate_media::migrate_media,
	migrate_profile_keys::migrate_profile_keys,
	moderation::migrate as migrate_moderation,
	prev_content::restore_prev_content,
	rebuild_roomid_tscount_pducount::rebuild_roomid_tscount_pducount,
	redactions::restore_redactions,
	rekey_threaded_receipts::migrate as rekey_threaded_receipts,
	remove_backfilled_private_reads::migrate as remove_backfilled_private_reads,
	remove_remote_media_userid::remove_remote_media_userid,
	retroactively_fix_bad_data_from_roomuserid_joined::retroactively_fix_bad_data_from_roomuserid_joined,
	split_conduit_highlight_counts::split_conduit_highlight_counts,
	token_expiry::{
		Restore, migrate as migrate_token_expiry, restore as restore_token_expiry, restore_due,
	},
	upgrade_legacy_mediaid_user::upgrade_legacy_mediaid_user,
};
use crate::{
	Services,
	integrity::{
		find as find_check,
		forbidden_names::{
			Username, matched as forbidden_patterns, usernames as forbidden_usernames,
		},
	},
};

mod account_status;
mod clear;
mod clear_servername_status;
mod clear_state_local_error_memos;
mod conduit;
mod email_bindings;
mod fix_bad_double_separator_in_state_cache;
mod fix_hashed_sentinel_passwords;
mod fix_readreceiptid_readreceipt_duplicates;
mod fix_referencedevents_missing_sep;
mod import_conduit_knocks;
mod import_conduit_profiles;
pub(crate) mod injectivity;
pub mod manifold;
pub(crate) mod markers;
mod migrate_media;
mod migrate_profile_keys;
mod moderation;
mod prev_content;
mod rebuild_roomid_tscount_pducount;
pub(crate) mod redactions;
pub(crate) mod rekey_threaded_receipts;
pub(crate) mod remove_backfilled_private_reads;
mod remove_remote_media_userid;
mod retroactively_fix_bad_data_from_roomuserid_joined;
mod split_conduit_highlight_counts;
mod tally;
mod token_expiry;
mod upgrade_legacy_mediaid_user;

#[cfg(test)]
mod tests;

/// The current schema version.
/// - If database is opened at greater version we reject with error. The
///   software must be updated for backward-incompatible changes.
/// - If database is opened at lesser version we apply migrations up to this.
///   Note that named-feature migrations may also be performed when opening at
///   equal or lesser version. These are expected to be backward-compatible.
pub(crate) const DATABASE_VERSION: u64 = 17;

const SERVER_NAME_KEY: &[u8] = b"server_name";

const FORCE_MIGRATION_DELAY: Duration = Duration::from_secs(15);

pub(crate) const FIX_PDU_MISSING_ROOM_ID: &Marker =
	&Marker::new("fix_pdu_missing_room_id", markers::COMPATIBLE);

pub(crate) const SPLIT_CONDUIT_HIGHLIGHT: &Marker =
	&Marker::new("split_conduit_highlight", markers::COMPATIBLE);

pub(crate) const REBUILD_RELATESTO_TYPED: &Marker =
	&Marker::new("rebuild_relatesto_typed", markers::COMPATIBLE);

pub(crate) const REBUILD_THREAD_SUMMARIES: &Marker =
	&Marker::new("rebuild_thread_summaries", markers::COMPATIBLE);

pub(crate) const CLEAR_STATE_LOCAL_ERROR_MEMOS: &Marker =
	&Marker::new("clear_state_local_error_memos", markers::COMPATIBLE);

pub(crate) const REBUILD_LIVE_THREAD_ACTIVITY: &Marker =
	&Marker::new("rebuild_live_thread_activity", markers::COMPATIBLE);

pub(crate) const SEED_PUSHKEYSENDER_PUSHER: &Marker =
	&Marker::new("seed_pushkeysender_pusher", markers::COMPATIBLE);

pub(crate) const FIX_BAD_DOUBLE_SEPARATOR: &Marker =
	&Marker::new("fix_bad_double_separator_in_state_cache", markers::COMPATIBLE);

pub(crate) const FIX_ROOMUSERID_JOINED: &Marker =
	&Marker::new("retroactively_fix_bad_data_from_roomuserid_joined", markers::COMPATIBLE);

pub(crate) const FIX_REFERENCEDEVENTS_SEP: &Marker =
	&Marker::new("fix_referencedevents_missing_sep", markers::COMPATIBLE);

pub(crate) const FIX_READRECEIPT_DUPLICATES: &Marker =
	&Marker::new("fix_readreceiptid_readreceipt_duplicates", markers::COMPATIBLE);

pub(crate) const FIX_HASHED_SENTINEL_PASSWORDS: &Marker =
	&Marker::new("fix_hashed_sentinel_passwords", markers::COMPATIBLE);

pub(crate) const UPGRADE_LEGACY_MEDIAID_USER: &Marker =
	&Marker::new("upgrade_legacy_mediaid_user", markers::COMPATIBLE);

pub(crate) const REMOVE_REMOTE_MEDIA_USERID: &Marker =
	&Marker::new("remove_remote_media_userid", markers::COMPATIBLE);

pub(crate) const REBUILD_ROOMID_TSCOUNT_PDUCOUNT: &Marker =
	&Marker::new("rebuild_roomid_tscount_pducount", markers::COMPATIBLE);

pub(crate) const MIGRATE_PROFILE_KEYS: &Marker =
	&Marker::new("migrate_profile_keys_to_useridprofilekey", markers::COMPATIBLE);

pub(crate) const CLEAR_SERVERNAME_STATUS: &Marker =
	&Marker::new("clear_servername_status", markers::COMPATIBLE);

pub(crate) const IMPORTED_CONDUIT_KNOCKS: &Marker =
	&Marker::new("imported_conduit_knocks", markers::COMPATIBLE);

/// Retired: older builds rebuild the thread index under this marker.
///
/// A fresh database still stamps it, so an older build opening it does not run
/// that rebuild.
pub(crate) const REBUILD_THREAD_ACTIVITY: &Marker =
	&Marker::new("rebuild_thread_activity", markers::COMPATIBLE);

pub(crate) const ADOPT_ACCOUNT_STATUS: &Marker =
	&Marker::new("adopt_foreign_account_status", markers::COMPATIBLE);

pub(crate) const ADOPT_EMAIL_BINDINGS: &Marker =
	&Marker::new("adopt_foreign_email_bindings", markers::COMPATIBLE);

pub(crate) const ADOPT_MODERATION: &Marker =
	&Marker::new("adopt_foreign_moderation", markers::COMPATIBLE);

/// Stamped once the media directory names files by their sha256 names.
///
/// The rename from the legacy names and the Conduit media import both stamp it,
/// and the startup media check runs only on a database carrying it.
pub(crate) const SHA256_MEDIA: &Marker = &Marker::new("feat_sha256_media", markers::COMPATIBLE);

/// A marker written by a sibling conduwuit-lineage server but never by tuwunel.
/// Its presence identifies a foreign database at a higher schema number even
/// after tuwunel has stamped its own `server_name`, so a database opened by
/// both servers in turn keeps booting rather than being refused as too new.
const FOREIGN_LINEAGE_MARKER: &[u8] = b"populate_userroomid_leftstate_table";

/// Inline budget for a local user id assembled from a foreign localpart.
type UserIdBuf = SmallString<[u8; 48]>;

/// Inline budget for the server name a database's stamp records.
type ServerNameBuf = SmallString<[u8; 48]>;

type Stamps = SmallVec<[Stamp; 1]>;

/// A step stamp that [`rerun`] removed or found absent.
///
/// The admin command lists one per marker, so an operator sees which startup
/// steps the next start runs again.
#[derive(Clone, Copy)]
pub struct Stamp {
	/// The marker naming the step.
	pub marker: &'static str,

	/// Whether the marker was there to remove; without it the step was pending.
	pub cleared: bool,
}

/// What [`rerun`] does for an integrity check.
///
/// Every check has an entry, so a check added without a decision on its repair
/// fails the table's test.
#[derive(Clone, Copy)]
enum Rerun {
	/// Clears these markers in order, whose steps are safe to run twice.
	Clear(&'static [&'static Marker]),

	/// Refuses, for this reason.
	Refuse(&'static str),
}

/// The steps every database records as settled, whether they ran or it began
/// current.
///
/// Stamped together on a fresh database, so this list is also what an integrity
/// check of the schema expects to find. A step gated on a foreign source is
/// listed too when a fresh database must never run it, as each adoption is. The
/// knock import is not, since it reads its marker only once its source is found.
pub(crate) const MARKERS: [&Marker; 26] = [
	SHA256_MEDIA,
	FIX_PDU_MISSING_ROOM_ID,
	FIX_BAD_DOUBLE_SEPARATOR,
	FIX_ROOMUSERID_JOINED,
	FIX_REFERENCEDEVENTS_SEP,
	FIX_READRECEIPT_DUPLICATES,
	rekey_threaded_receipts::MARKER,
	remove_backfilled_private_reads::MARKER,
	FIX_HASHED_SENTINEL_PASSWORDS,
	UPGRADE_LEGACY_MEDIAID_USER,
	REMOVE_REMOTE_MEDIA_USERID,
	REBUILD_ROOMID_TSCOUNT_PDUCOUNT,
	REBUILD_RELATESTO_TYPED,
	MIGRATE_PROFILE_KEYS,
	REBUILD_THREAD_SUMMARIES,
	CLEAR_SERVERNAME_STATUS,
	CLEAR_STATE_LOCAL_ERROR_MEMOS,
	ADOPT_MODERATION,
	ADOPT_ACCOUNT_STATUS,
	ADOPT_EMAIL_BINDINGS,
	token_expiry::RESTORE,
	token_expiry::ADOPT,
	redactions::MARKER,
	prev_content::MARKER,
	REBUILD_LIVE_THREAD_ACTIVITY,
	SEED_PUSHKEYSENDER_PUSHER,
];

/// How the repair of each integrity check is scheduled, or why it cannot be.
///
/// These repairs run from the startup ladder, so one is scheduled by clearing
/// its step's stamp. Only a step safe to run twice lists its markers;
/// clearing the summaries also clears the activity index, which the ladder
/// rebuilds after them because a summary rebuild can empty a thread.
static RERUNS: &[(&str, Rerun)] = &[
	("schema", Refuse(NO_REPAIR)),
	("columns", Refuse(NO_REPAIR)),
	("unused-columns", Refuse(NO_REPAIR)),
	("pdu-room-ids", Clear(&[FIX_PDU_MISSING_ROOM_ID])),
	("joined-keys", Refuse(UNVERIFIED)),
	("referenced-events", Refuse(UNVERIFIED)),
	("read-receipts", Refuse(UNVERIFIED)),
	("private-reads", Clear(&[remove_backfilled_private_reads::MARKER])),
	("highlight-keys", Clear(&[SPLIT_CONDUIT_HIGHLIGHT])),
	("media-uploader-keys", Refuse(UNVERIFIED)),
	("remote-media-uploaders", Refuse(UNVERIFIED)),
	("legacy-media-names", Refuse(MEDIA_RENAME)),
	("media-files", Refuse(MEDIA_CHECKUP)),
	("profile-values", Refuse(PROFILE_COPY)),
	("sentinel-passwords", Refuse(UNVERIFIED)),
	("forbidden-usernames", Refuse(NO_REPAIR)),
	("forbidden-aliases", Refuse(NO_REPAIR)),
	("alias-listing", Refuse(RELIST)),
	("joined-members", Refuse(UNVERIFIED)),
	("foreign-moderation", Refuse(ADOPTION)),
	("foreign-account-status", Refuse(ADOPTION)),
	("foreign-email-bindings", Refuse(ADOPTION)),
	("foreign-token-expiry", Refuse(ADOPTION)),
	("timestamp-index", Refuse(UNVERIFIED)),
	("relation-index", Clear(&[REBUILD_RELATESTO_TYPED])),
	("unrecorded-redactions", Refuse(REDACTIONS)),
	(
		"thread-summaries",
		Clear(&[REBUILD_LIVE_THREAD_ACTIVITY, REBUILD_THREAD_SUMMARIES]),
	),
	("thread-activity", Clear(&[REBUILD_LIVE_THREAD_ACTIVITY])),
	("short-ids", Refuse(OUTCOME_RECORD)),
];

const NO_REPAIR: &str = "it has no repair";

const RELIST: &str = "it has no repair; `!admin rooms alias set --force` lists an alias again, \
                      and makes the server user its creator";

const UNVERIFIED: &str = "a second run of its repair has not been verified safe";

const MEDIA_CHECKUP: &str =
	"its repair keeps no stamp and runs at every start while media.startup_check is set";

const MEDIA_RENAME: &str =
	"a second run would also bring back imported Conduit media deleted here since";

const PROFILE_COPY: &str =
	"its step also copies profile fields from older columns over the current ones";

const ADOPTION: &str = "its step adopts a foreign database's state once, and a second run would \
                        undo changes made here since";

const REDACTIONS: &str =
	"a second run of its repair could also record redactions this server refused";

const OUTCOME_RECORD: &str = "its repair is gated by the outcome it records rather than a stamp";

pub(crate) async fn migrations(services: &Services) -> Result {
	// Precedes every bypass below, so no setting skips the marker compatibility check.
	check_unknown_markers(&services.db).await?;

	if services.config.force_migration {
		warn!(
			delay = ?FORCE_MIGRATION_DELAY,
			"The force_migration option is set. THIS IS NOT INTENDED TO BE USED UNDER ANY \
			 NORMAL CIRCUMSTANCES AND YOU MAY BE CORRUPTING YOUR DATABASE BY PROCEEDING. \
			 Remove force_migration from the configuration to clear this warning; startup \
			 continues after the delay."
		);

		sleep(FORCE_MIGRATION_DELAY).await;
	}

	// Computed before check_server_name backfills SERVER_NAME_KEY, which would
	// otherwise mask a Conduit-lineage database (it carries no foreign marker).
	let foreign_lineage = is_foreign_lineage(services).await?;

	// Precedes every early return below, so no start restamps a newer database.
	check_newer_version(services, foreign_lineage).await?;

	if !services.config.database_migrations {
		check_owner(services).await?;

		if !marker_present(services, CLEAR_STATE_LOCAL_ERROR_MEMOS).await? {
			return Err!(Config(
				"database_migrations",
				"Local state memo invalidation is pending. Enable database_migrations for one \
				 startup, then this setting may be disabled again."
			));
		}

		warn!("Skipping database migrations due to configuration...");
		return Ok(());
	}

	// A stop before any step ran leaves nothing to resume from.
	services.server.check_running()?;

	let users_count = services.users.count().await;
	if users_count == 0 {
		return fresh(services).await;
	}

	check_supported_version(services).await?;
	check_server_name(services).await?;

	services.server.check_running()?;

	// Repairs residue rather than the schema, so it sits behind the gates
	// that can still refuse this database.
	fix_injectivity(services).await?;

	let migrated = migrate(services).await;

	services.server.progress.end();

	migrated.inspect_err(|error| {
		if error.is_interrupted() {
			warn!(
				"Stopped during database migrations. The steps that completed are recorded; the \
				 rest run on the next start."
			);
		}
	})
}

/// Whether the database comes from a foreign (non-tuwunel) lineage.
///
/// A database predating our SERVER_NAME_KEY stamp is foreign, as is one
/// carrying a conduwuit-lineage migration marker, which persists even after we
/// stamp ours. Must be read before the server_name backfill, which removes the
/// first signal. Only a missing record is absence; a failed read propagates.
async fn is_foreign_lineage(services: &Services) -> Result<bool> {
	let db = &services.db;

	if !loose_present(db, SERVER_NAME_KEY).await? {
		return Ok(true);
	}

	loose_present(db, FOREIGN_LINEAGE_MARKER).await
}

/// Refuses a database of this build's lineage recorded above its schema version.
///
/// The number is comparable only within tuwunel's own lineage: a foreign
/// database numbers its schema on a colliding ladder, so
/// [`is_foreign_lineage`] exempts it. The check runs ahead of every early
/// return, so neither a start that skips migrations nor one that finds no users
/// restamps a newer database; force_migration overrides it for a deliberate
/// downgrade.
async fn check_newer_version(services: &Services, foreign_lineage: bool) -> Result {
	let discovered = recorded_version(services).await?;

	if discovered > DATABASE_VERSION && !foreign_lineage && !services.config.force_migration {
		return Err!(Database(
			"Database schema version {discovered} is newer than this build supports \
			 ({DATABASE_VERSION}). Upgrade tuwunel to a build supporting this database."
		));
	}

	Ok(())
}

/// The schema version a database records; zero when no start has stamped one.
///
/// Only a missing record is zero. A failed read, or a record that is not eight
/// bytes, is an error, so neither passes for an old or an unstamped database.
#[tracing::instrument(level = "debug", skip_all)]
async fn recorded_version(services: &Services) -> Result<u64> {
	let record = services
		.globals
		.db
		.database_version_record()
		.map(NotFound::present)
		.await?;

	record.as_deref().map_or(Ok(0), |version| {
		u64_from_bytes(version)
			.map_err(|error| err!(Database("Database schema version does not decode: {error}")))
	})
}

/// Refuses a database whose stamp names another server, by the stamp alone.
///
/// It writes nothing, so a start that skips migrations, a read-only one
/// included, runs it. A database without a stamp passes: only the backfill can
/// prove its owner, and only a start that migrates runs that.
async fn check_owner(services: &Services) -> Result {
	stamped_owner(services)
		.await?
		.map_or(Ok(()), |existing| check_owned(&existing, &services.server.name))
}

/// The server name a database's stamp records.
///
/// Only a missing record is `None`. A failed read, or a stamp that does not
/// decode, is an error, so neither passes for an unstamped database.
#[tracing::instrument(level = "debug", skip_all)]
async fn stamped_owner(services: &Services) -> Result<Option<ServerNameBuf>> {
	services.db["global"]
		.get(SERVER_NAME_KEY)
		.await
		.present()?
		.as_deref()
		.map(deserialize_from_slice)
		.transpose()
}

fn check_owned(existing: &str, server_name: &ServerName) -> Result {
	if server_name != existing {
		return Err!(Database(
			"Database belongs to {existing}; configured server name is {server_name}. Cannot \
			 reuse."
		));
	}

	Ok(())
}

/// Refuses a database recorded below the oldest schema version this build
/// migrates from.
///
/// It runs after the fresh test, since a database no start has stamped reads as
/// version zero.
async fn check_supported_version(services: &Services) -> Result {
	let discovered = recorded_version(services).await?;

	if discovered < 13 {
		return Err!(Database("Database schema version {discovered} is no longer supported"));
	}

	Ok(())
}

/// Matrix resource ownership is based on the server name.
///
/// Changing it requires recreating the database from scratch. The marker is
/// stamped once in fresh(); pre-marker databases are backfilled by probing for
/// any user from the configured server. Only a missing marker is backfilled;
/// a failed read or a marker that does not decode refuses the start.
async fn check_server_name(services: &Services) -> Result {
	match stamped_owner(services).await? {
		| None => backfill_server_name(services).await,
		| Some(existing) => check_owned(&existing, &services.server.name),
	}
}

/// Stamp the marker on a database that pre-dates SERVER_NAME_KEY by probing
/// for any user from the configured server. If none, the database belongs
/// to a different server and reuse is refused.
async fn backfill_server_name(services: &Services) -> Result {
	let server_name = &services.server.name;

	services
		.users
		.stream()
		.ready_any(|user_id| services.globals.user_is_local(user_id))
		.await
		.into_option()
		.ok_or_else(|| {
			err!(Database(
				"Database has no users from {server_name}; refusing to reuse with this \
				 server_name."
			))
		})?;

	// Ahead of the name, so a start that ends between the two writes leaves a
	// database the next start still accepts.
	stamp_foreign_version(services).await?;

	services.db["global"].insert(SERVER_NAME_KEY, server_name.as_str());
	info!(%server_name, "Stamped server_name marker on upgraded database");

	Ok(())
}

/// Claims this build's schema version on a foreign database numbered above it.
///
/// Once the server name is stamped, a database without a lineage key reads as
/// this build's own, and a version above this build's would refuse every later
/// start. The step markers still decide what runs.
#[tracing::instrument(level = "debug", skip_all)]
async fn stamp_foreign_version(services: &Services) -> Result {
	let discovered = recorded_version(services).await?;

	if discovered > DATABASE_VERSION {
		services
			.globals
			.db
			.bump_database_version(DATABASE_VERSION);

		info!(
			"Database: stamped schema version {DATABASE_VERSION} over a higher discovered \
			 version {discovered} (foreign import)."
		);
	}

	Ok(())
}

pub(crate) async fn fresh(services: &Services) -> Result {
	let db = &services.db;

	services
		.globals
		.db
		.bump_database_version(DATABASE_VERSION);

	db["global"].insert(SERVER_NAME_KEY, services.server.name.as_str());

	// Older versions rebuild the thread index under the last marker.
	MARKERS
		.into_iter()
		.chain(once(REBUILD_THREAD_ACTIVITY))
		.try_stream()
		.try_for_each(|marker| stamp_marker(db, marker))
		.await?;

	mark_clean_injectivity(services).await?;

	// Create the admin room and server user on first run
	if services.config.admin.room.create {
		crate::admin::create_admin_room(services)
			.boxed() // size firewall
			.await?;
	}

	warn!("Created new RocksDB database with version {DATABASE_VERSION}");

	Ok(())
}

/// Stamps a fresh database as the last release before the state migration left
/// one.
///
/// It stamps the markers that release gave a fresh database, each a loose key,
/// and that release's version. The state migration is left pending, so a test
/// database seeded on it takes that step at its next start.
#[cfg(test)]
pub(crate) async fn legacy_fresh(services: &Services) -> Result {
	let db = &services.db;

	services
		.globals
		.db
		.bump_database_version(manifold::LEGACY_VERSION);

	db["global"].insert(SERVER_NAME_KEY, services.server.name.as_str());

	assert_eq!(
		marker_storage(db).await?,
		Storage::Loose,
		"a namespaced database is no release's before the state migration"
	);

	MARKERS
		.into_iter()
		.filter(|marker| marker.ne(&manifold::MARKER))
		.chain(once(REBUILD_THREAD_ACTIVITY))
		.try_stream()
		.try_for_each(|marker| stamp_marker(db, marker))
		.await?;

	mark_clean_injectivity(services).await
}

/// Reports whether a database holds nothing a migration could act on.
///
/// Fresh needs no users, no room pointer, no legacy snapshot, and no other
/// server's name stamped: a database without users that still holds state takes
/// the migrations, and one another server owns meets the server name check.
///
/// # Errors
///
/// When a column or the stamp fails to read.
#[cfg_attr(
	not(test),
	expect(
		dead_code,
		reason = "startup decides by it once the state migration joins the ladder"
	)
)]
pub(crate) async fn is_fresh(services: &Services) -> Result<bool> {
	if has_row(services, "userid_password").await?
		|| has_row(services, "roomid_shortstatehash").await?
		|| has_row(services, "shortstatehash_statediff").await?
	{
		return Ok(false);
	}

	let fresh = stamped_owner(services)
		.await?
		.is_none_or(|owner| services.server.name == *owner);

	Ok(fresh)
}

/// Apply any migrations
pub(crate) async fn migrate(services: &Services) -> Result {
	let db = &services.db;

	services.server.check_running()?;

	let target_version = DATABASE_VERSION;
	let discovered = services.globals.db.database_version().await;

	migrate_media(services).await?;

	run_once(services, FIX_PDU_MISSING_ROOM_ID, migrate_pdus).await?;

	import_conduit_knocks(services).await?;

	import_conduit_profiles(services).await?;

	run_once(services, SPLIT_CONDUIT_HIGHLIGHT, split_conduit_highlight_counts).await?;

	// The next two repairs fix a conduwuit-era roomuserid_joined bug Conduit
	// never had; record them done for a Conduit database instead of running.
	if db
		.open_cf("servernamemediaid_metadata")?
		.is_some()
	{
		stamp_marker(db, FIX_BAD_DOUBLE_SEPARATOR).await?;
		stamp_marker(db, FIX_ROOMUSERID_JOINED).await?;
	}

	run_once(services, FIX_BAD_DOUBLE_SEPARATOR, fix_bad_double_separator_in_state_cache).await?;

	run_once(
		services,
		FIX_ROOMUSERID_JOINED,
		retroactively_fix_bad_data_from_roomuserid_joined,
	)
	.await?;

	run_once(services, FIX_REFERENCEDEVENTS_SEP, fix_referencedevents_missing_sep).await?;

	run_once(services, FIX_READRECEIPT_DUPLICATES, fix_readreceiptid_readreceipt_duplicates)
		.await?;

	run_once(services, rekey_threaded_receipts::MARKER, rekey_threaded_receipts).await?;

	run_once(
		services,
		remove_backfilled_private_reads::MARKER,
		remove_backfilled_private_reads,
	)
	.await?;

	until_finished(services, FIX_HASHED_SENTINEL_PASSWORDS, fix_hashed_sentinel_passwords)
		.await?;

	run_once(services, UPGRADE_LEGACY_MEDIAID_USER, upgrade_legacy_mediaid_user).await?;
	run_once(services, REMOVE_REMOTE_MEDIA_USERID, remove_remote_media_userid).await?;

	run_once(services, REBUILD_ROOMID_TSCOUNT_PDUCOUNT, rebuild_roomid_tscount_pducount).await?;

	run_once(services, REBUILD_RELATESTO_TYPED, async |services: &Services| {
		services
			.pdu_metadata
			.rebuild_typed_relations()
			.await
	})
	.await?;

	run_once(services, MIGRATE_PROFILE_KEYS, migrate_profile_keys).await?;

	run_once(services, REBUILD_THREAD_SUMMARIES, rebuild_thread_summaries).await?;

	if pending(services, CLEAR_SERVERNAME_STATUS).await? {
		clear_servername_status(services).await?;
	}

	if pending(services, CLEAR_STATE_LOCAL_ERROR_MEMOS).await? {
		clear_state_local_error_memos(services).await?;
	}

	run_once(services, ADOPT_MODERATION, migrate_moderation).await?;
	run_once(services, ADOPT_ACCOUNT_STATUS, migrate_account_status).await?;
	run_once(services, ADOPT_EMAIL_BINDINGS, migrate_email_bindings).await?;

	// The restore hands adopted rows back to the adoption, so it runs first.
	until_finished(services, token_expiry::RESTORE, async |services: &Services| {
		let tokenexpires = match restore_due(services)? {
			| Restore::Finished => return Ok(true),
			| Restore::Waiting => return Ok(false),
			| Restore::Due(tokenexpires) => tokenexpires,
		};

		// Handed back before the walk, so however it ends the restored rows are
		// the adoption's to own.
		remove_marker(&services.db, token_expiry::ADOPT)?;
		restore_token_expiry(services, &tokenexpires).await?;

		Ok(true)
	})
	.await?;

	until_finished(services, token_expiry::ADOPT, migrate_token_expiry).await?;

	run_once(services, redactions::MARKER, restore_redactions).await?;

	run_once(services, prev_content::MARKER, restore_prev_content).await?;

	// Runs after the summary and redaction passes, which can empty a thread.
	run_once(services, REBUILD_LIVE_THREAD_ACTIVITY, async |services: &Services| {
		services.threads.rebuild_thread_activity().await
	})
	.await?;

	run_once(services, SEED_PUSHKEYSENDER_PUSHER, seed_pushkeysender_pusher).await?;

	services.server.check_running()?;

	// A newer database of ours was refused, so this lowers a version only under
	// force_migration, or on a foreign database that already carried our name stamp.
	services
		.globals
		.db
		.bump_database_version(target_version);

	match discovered.cmp(&target_version) {
		| Ordering::Less =>
			info!("Database: migrated schema version from {discovered} to {target_version}."),
		| Ordering::Greater => warn!(
			"Database: stamped schema version {target_version} over a higher discovered version \
			 {discovered} (forced downgrade or foreign import)."
		),
		| Ordering::Equal => {},
	}

	warn_forbidden_names(services).await?;

	info!("Loaded RocksDB database with schema version {DATABASE_VERSION}");

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn seed_pushkeysender_pusher(services: &Services) -> Result {
	let db = &services.db;
	let index = &db["pushkeysender_pusher"];

	db["senderkey_pusher"]
		.keys()
		.map_ok(|(user, pushkey): (&UserId, &str)| index.put_raw((pushkey, user), []))
		.try_collect::<()>()
		.await
}

/// Rebuilds every stored thread summary, logging how many roots changed.
///
/// Failed roots are logged rather than returned, so a caller stamps its marker
/// over them; a failed scan of the roots fails the step, which runs again on the
/// next boot.
async fn rebuild_thread_summaries(services: &Services) -> Result {
	let (changed, failed) = services
		.threads
		.rebuild_thread_summaries()
		.await?;

	if failed == 0 {
		info!(roots = changed, "Rebuilt thread summaries.");
	} else {
		warn!(roots = changed, failed, "Rebuilt thread summaries with failed roots.");
	}

	Ok(())
}

/// Runs a pass whose work may wait on a condition outside the database.
///
/// The marker is stamped only once the pass reports it finished, so a pass that
/// waits runs again on a later boot.
async fn until_finished<F>(services: &Services, marker: &Marker, pass: F) -> Result
where
	F: AsyncFnOnce(&Services) -> Result<bool>,
{
	if pending(services, marker).await? {
		let finished = Box::pin(pass(services)).await?; // size firewall

		if finished {
			stamp_marker(&services.db, marker).await?;
		}
	}

	Ok(())
}

/// Runs a pass that finishes whenever it succeeds, stamping its marker.
///
/// A pass that fails leaves the marker unstamped, so the next boot runs it again.
async fn run_once<F>(services: &Services, marker: &Marker, pass: F) -> Result
where
	F: AsyncFnOnce(&Services) -> Result,
{
	if pending(services, marker).await? {
		Box::pin(pass(services)).await?; // size firewall

		stamp_marker(&services.db, marker).await?;
	}

	Ok(())
}

/// Warns about existing names the configuration now forbids.
///
/// The patterns are advisory rather than enforced retroactively, so a match
/// only names the user or the alias in the log, as the forbidden name checks
/// report them. The aliases are walked room by room, as listed in
/// `roomid_shortroomid`, each read once to confirm its room. Neither walk runs
/// when its own pattern list is empty or once shutdown begins.
async fn warn_forbidden_names(services: &Services) -> Result {
	let progress = &services.server.progress;

	services.server.check_running()?;

	if !services
		.config
		.registration
		.forbidden_usernames
		.is_empty()
	{
		progress.begin("scan_forbidden_usernames");

		forbidden_usernames(services)
			.ready_try_for_each(|Username { user_id, patterns }| {
				warn!(%user_id, %patterns, "User matches forbidden username patterns");
				Ok(())
			})
			.await?;
	}

	services.server.check_running()?;

	if !services
		.config
		.rooms
		.forbidden_alias_names
		.is_empty()
	{
		progress.begin("scan_forbidden_alias_names");

		services
			.metadata
			.iter_ids()
			.map(|room_id| {
				services
					.server
					.check_running()
					.map(|()| room_id.to_owned())
			})
			.try_for_each(async |room_id| scan_room_aliases(services, &room_id).await)
			.await?;
	}

	Ok(())
}

async fn scan_room_aliases(services: &Services, room_id: &RoomId) -> Result {
	let patterns = &services.config.rooms.forbidden_alias_names;

	services
		.alias
		.local_aliases_for_room(room_id)
		.map(|alias| services.server.check_running().map(|()| alias))
		.ready_try_for_each(|alias| {
			if let Some(patterns) = forbidden_patterns(patterns, alias.alias()) {
				warn!(
					%room_id,
					%alias,
					%patterns,
					"Room alias matches the following forbidden alias name patterns"
				);
			}

			Ok(())
		})
		.await
}

/// Whether a named migration step still needs to run, refusing once shutdown
/// begins.
///
/// A step gate is the safe place to observe a stop request: every step that has
/// already run stamped its marker, so the ladder is consistent here and the
/// remaining steps resume on the next start. A step about to run is also named
/// as the phase in flight, so the operator sees which one a long boot is
/// spending its time on.
async fn pending(services: &Services, marker: &Marker) -> Result<bool> {
	services.server.check_running()?;

	let pending = !marker_present(services, marker).await?;

	if pending {
		services.server.progress.begin(marker.name);
	}

	Ok(pending)
}

/// Schedules the repair of an integrity check for the next start.
///
/// The repair is left to the startup ladder, which runs while nothing else
/// writes: this removes the stamps of the steps carrying it, and the next start
/// with migrations enabled runs them again. A check whose steps are not safe to
/// run twice is refused with the reason, as is a database that cannot be written.
#[tracing::instrument(level = "debug", skip_all)]
pub async fn rerun(services: &Services, check: &str) -> Result<impl Iterator<Item = Stamp>> {
	let markers = rerun_markers(check)?;

	if services.db.is_read_only() {
		return Err!("scheduling a repair needs a writable database");
	}

	// Every read precedes every removal, so a failed read schedules nothing.
	let stamps: Stamps = markers
		.iter()
		.copied()
		.stream()
		.then(|marker| stamp(services, marker))
		.try_collect()
		.await?;

	remove_markers(&services.db, markers.iter().copied())?;

	Ok(stamps.into_iter())
}

fn rerun_markers(name: &str) -> Result<&'static [&'static Marker]> {
	let check = find_check(name).ok_or_else(|| err!("no integrity check is named {name}"))?;

	let rerun = RERUNS
		.iter()
		.find(|(listed, _)| *listed == check.name)
		.map_or(Refuse(NO_REPAIR), |&(_, rerun)| rerun);

	match rerun {
		| Clear(markers) => Ok(markers),
		| Refuse(reason) => Err!("cannot schedule a repair for {name}: {reason}"),
	}
}

#[tracing::instrument(level = "debug", skip_all)]
async fn stamp(services: &Services, marker: &Marker) -> Result<Stamp> {
	let cleared = marker_present(services, marker).await?;

	Ok(Stamp { marker: marker.name, cleared })
}

/// Reports whether a migration step has stamped its marker, in the storage the
/// database's layout names.
///
/// Only a missing marker reads as absent. A read that fails propagates, so a
/// step is never skipped on the strength of a failed read.
pub(crate) async fn marker_present(services: &Services, marker: &Marker) -> Result<bool> {
	stamped(&services.db, marker)
		.await
		.inspect_err(|error| warn!(%marker, %error, "Migration marker failed to read"))
}

/// Assembles a local user id from a localpart a foreign column records.
///
/// The id is formatted into an inline buffer and parsed from that slice, which
/// keeps a short id in inline storage; parsing against a server name instead
/// routes through an over-allocated `String` and spills to the heap.
pub(crate) fn local_user_id(localpart: &str, server_name: &ServerName) -> Option<OwnedUserId> {
	let user_id: UserIdBuf = format_small_string!("@{localpart}:{server_name}");

	UserId::parse(user_id.as_str()).ok()
}
