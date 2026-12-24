use std::{
	collections::HashSet,
	ffi::{OsStr, OsString},
	io,
	path::{Path, PathBuf},
	sync::Arc,
	time::Instant,
};

use tuwunel_core::{
	Config, Result, debug, debug_info, debug_warn, error,
	error::inspect_debug_log,
	info,
	utils::{ReadyExt, stream::TryIgnore},
	warn,
};
use tuwunel_database::{Database, Map};

use crate::{Services, integrity::media_files::listing};

struct MediaStorage<'a> {
	database: &'a Arc<Database>,
	mediaid_file: &'a Arc<Map>,
	mediaid_user: &'a Arc<Map>,
}

/// Migrates a media directory from legacy base64 file names to sha2 file names.
///
/// Returns whether the pass finished. It waits, renaming nothing, while none of
/// the recorded files is found, since their volume may not be mounted yet. All
/// errors are fatal. The caller stamps the database only once this finishes, so
/// a pass that fails or waits runs again on the next boot.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn migrate_sha256_media(services: &Services) -> Result<bool> {
	let db = &services.db;
	let config = &services.server.config;

	warn!("Migrating legacy base64 file names to sha256 file names");
	let mediaid_file = &db["mediaid_file"];

	// Move old media files to new names
	let mut changes = Vec::<(PathBuf, PathBuf)>::new();
	mediaid_file
		.raw_keys()
		.ignore_err()
		.ready_for_each(|key| {
			let old = services.media.get_media_path_b64(key);
			let new = services.media.get_media_path_sha256(key);
			debug!(?key, ?old, ?new, num = changes.len(), "change");
			changes.push((old, new));
		})
		.await;

	let found = changes
		.iter()
		.any(|(old_path, path)| path.exists() || old_path.exists());

	if !found && !changes.is_empty() {
		warn!(
			dir = ?services.media.get_media_dir(),
			rows = changes.len(),
			"None of the recorded media files was found, so none was renamed. The next start \
			 tries again."
		);

		return Ok(false);
	}

	// move the file to the new location
	for (old_path, path) in changes {
		// A link an earlier run left; renaming it would replace the file it names.
		if old_path.is_symlink() && path.exists() {
			continue;
		}

		if old_path.exists() {
			tokio::fs::rename(&old_path, &path).await?;
			if config.media.compat_file_link {
				symlink_file(&path, &old_path).await?;
			}
		}
	}

	info!("Finished applying sha256_media");
	Ok(true)
}

/// Check is run on startup for prior-migrated media directories. This handles:
/// - Going back and forth to non-sha256 legacy binaries (e.g. upstream).
/// - Deletion of artifacts in the media directory which will then fall out of
///   sync with the database.
pub(crate) async fn checkup_sha256_media(services: &Services) -> Result {
	use crate::media::encode_key;

	debug!("Checking integrity of media directory");
	let db = &services.db;
	let media = &services.media;
	let config = &services.server.config;
	let mediaid_file = &db["mediaid_file"];
	let mediaid_user = &db["mediaid_user"];
	let storage = MediaStorage { database: db, mediaid_file, mediaid_user };
	let timer = Instant::now();

	let dir = media.get_media_dir();
	let files: HashSet<OsString> = listing(&dir)
		.inspect_err(inspect_debug_log)
		.into_iter()
		.flatten()
		.filter_map(Result::ok)
		.collect();

	for key in media.db.get_all_media_keys().await {
		let new_path = media.get_media_path_sha256(&key).into_os_string();
		let old_path = media.get_media_path_b64(&key).into_os_string();
		if let Err(e) =
			handle_media_check(&storage, config, &files, &key, &new_path, &old_path).await
		{
			error!(
				media_id = ?encode_key(&key), ?new_path, ?old_path,
				"Failed to resolve media check failure: {e}"
			);
		}
	}

	debug_info!(
		elapsed = ?timer.elapsed(),
		"Finished checking media directory"
	);

	Ok(())
}

async fn handle_media_check(
	storage: &MediaStorage<'_>,
	config: &Config,
	files: &HashSet<OsString>,
	key: &[u8],
	new_path: &OsStr,
	old_path: &OsStr,
) -> Result {
	use crate::media::encode_key;

	let new_exists = files.contains(new_path);
	let old_exists = files.contains(old_path);
	let old_is_symlink = async || {
		tokio::fs::symlink_metadata(old_path)
			.await
			.is_ok_and(|md| md.is_symlink())
	};

	if config.media.prune_missing && !old_exists && !new_exists {
		error!(
			media_id = ?encode_key(key), ?new_path, ?old_path,
			"Media is missing at all paths. Removing from database..."
		);

		let mut txn = storage.database.txn();

		txn.del_raw(storage.mediaid_file, key);
		txn.del_raw(storage.mediaid_user, key);
		txn.execute();
	}

	if config.media.compat_file_link && !old_exists && new_exists {
		debug_warn!(
			media_id = ?encode_key(key), ?new_path, ?old_path,
			"Media found but missing legacy link. Fixing..."
		);

		symlink_file(&new_path, &old_path).await?;
	}

	if config.media.compat_file_link && !new_exists && old_exists {
		debug_warn!(
			media_id = ?encode_key(key), ?new_path, ?old_path,
			"Legacy media found without sha256 migration. Fixing..."
		);

		debug_assert!(
			old_is_symlink().await,
			"Legacy media not expected to be a symlink without an existing sha256 migration."
		);

		tokio::fs::rename(&old_path, &new_path).await?;
		symlink_file(&new_path, &old_path).await?;
	}

	if !config.media.compat_file_link && old_exists && old_is_symlink().await {
		debug_warn!(
			media_id = ?encode_key(key), ?new_path, ?old_path,
			"Legacy link found but compat disabled. Cleansing symlink..."
		);

		debug_assert!(
			new_exists,
			"sha256 migration into new file expected prior to cleaning legacy symlink here."
		);

		tokio::fs::remove_file(&old_path).await?;
	}

	Ok(())
}

/// Links `link` to the file at `target`.
///
/// `tokio::fs::symlink` is unix-only. Windows distinguishes a link to a file
/// from a link to a directory and offers `symlink_file` for the former, which
/// is what every caller here wants. Elsewhere there is no portable equivalent
/// to call.
async fn symlink_file(target: impl AsRef<Path>, link: impl AsRef<Path>) -> io::Result<()> {
	#[cfg(unix)]
	{
		tokio::fs::symlink(target, link).await
	}

	#[cfg(windows)]
	{
		tokio::fs::symlink_file(target, link).await
	}

	#[cfg(not(any(unix, windows)))]
	{
		_ = (target, link);

		Err(io::Error::new(
			io::ErrorKind::Unsupported,
			"Symlinks are not supported on this platform.",
		))
	}
}
