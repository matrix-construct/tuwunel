use std::{
	collections::BTreeSet,
	fs::read_dir,
	path::Path,
	sync::{Arc, OnceLock, atomic::AtomicU32},
};

use rocksdb::{ColumnFamilyDescriptor, Options, WriteOptions};
use tuwunel_core::{
	Result, debug, debug_warn, err, error, implement, info, itertools::Itertools, trace, warn,
};

use super::{
	Db, Engine, backup::restore, cf_opts::cf_options, context, db_opts::db_options, descriptor,
	descriptor::Descriptor, repair::repair,
};
use crate::{Context, or_else};

#[implement(Engine)]
#[tracing::instrument(skip_all)]
pub(crate) async fn open(ctx: Arc<Context>, desc: &[Descriptor]) -> Result<Arc<Self>> {
	let server = &ctx.server;
	let config = &server.config;
	let path = &config.database_path;

	context::before_open(&ctx, path)?;

	if let Some(backup_id) = config.database_restore_backup {
		match server.claim_backup_restore() {
			| true => restore(&ctx, backup_id)?,
			| false => {
				info!(%backup_id, "Restore already claimed by this process; not restoring again");
			},
		}
	}

	let db_opts = db_options(
		config,
		&ctx.env.lock().expect("environment locked"),
		&ctx.row_cache.lock().expect("row cache locked"),
	)?;

	let existing = Self::discover_cfs(path, &db_opts)?;
	let (cfds, dropped) = Self::configure_cfds(&ctx, &db_opts, desc, &existing)?;
	let num_cfds = cfds.len();
	debug!("Configured {num_cfds} column descriptors...");

	let load_time = std::time::Instant::now();

	// The listing stays the one taken before the repair, which can leave a family out.
	if config.rocksdb.repair {
		repair(&db_opts, &config.database_path)?;
	}

	debug!("Opening database...");
	let db = match () {
		| () if config.rocksdb.read_only =>
			Db::open_cf_descriptors_read_only(&db_opts, path, cfds, false),
		| () if config.rocksdb.secondary =>
			Db::open_cf_descriptors_as_secondary(&db_opts, path, path, cfds),
		| () => Db::open_cf_descriptors(&db_opts, path, cfds),
	}
	.or_else(or_else)?;

	if !config.rocksdb.read_only && !config.rocksdb.secondary {
		drop_columns(dropped.iter().map(String::as_str), |name| {
			db.drop_cf(name).or_else(or_else)
		})?;
	}

	info!(
		columns = num_cfds,
		sequence = %db.latest_sequence_number(),
		time = ?load_time.elapsed(),
		"Opened database."
	);

	Ok(Arc::new(Self {
		db,
		pool: ctx.pool.clone(),
		ctx: ctx.clone(),
		read_only: config.rocksdb.read_only,
		secondary: config.rocksdb.secondary,
		checksums: config.rocksdb.checksums,
		write_options: WriteOptions::default(),
		cf_index: OnceLock::new(),
		corks: AtomicU32::new(0),
		existed: existing,
	}))
}

pub(super) fn drop_columns<N>(
	names: impl IntoIterator<Item = N>,
	mut drop: impl FnMut(&str) -> Result,
) -> Result
where
	N: AsRef<str>,
{
	let failed = names
		.into_iter()
		.filter(|name| {
			let name = name.as_ref();
			debug!(%name, "Deleting dropped database column");

			drop(name)
				.inspect_err(|error| {
					error!(%name, ?error, "Failed to delete dropped database column");
				})
				.is_err()
		})
		.collect::<Vec<_>>();

	failed.is_empty().then_some(()).ok_or_else(|| {
		err!(Database(
			"Failed to delete {} dropped database columns: {}",
			failed.len(),
			failed
				.iter()
				.map(|name: &N| name.as_ref())
				.format(", ")
		))
	})
}

#[implement(Engine)]
#[tracing::instrument(name = "configure", skip_all)]
fn configure_cfds(
	ctx: &Arc<Context>,
	db_opts: &Options,
	desc: &[Descriptor],
	existing: &BTreeSet<String>,
) -> Result<(Vec<ColumnFamilyDescriptor>, Vec<String>)> {
	let server = &ctx.server;
	let config = &server.config;

	// Found columns which are not described.
	let missing = existing
		.iter()
		.map(String::as_str)
		.filter(|&name| name != "default")
		.filter(|&name| !desc.iter().any(|desc| desc.name == name));

	// Described columns which are not found.
	let creating = desc
		.iter()
		.filter(|desc| !desc.dropped)
		.filter(|desc| !existing.contains(desc.name));

	// Found columns which are described as dropped.
	let dropping = desc
		.iter()
		.filter(|desc| desc.dropped)
		.filter(|desc| existing.contains(desc.name))
		.filter(|_| !config.rocksdb.never_drop_columns);

	// Described dropped columns which are no longer found.
	let dropped = desc
		.iter()
		.filter(|desc| desc.dropped)
		.filter(|desc| !existing.contains(desc.name));

	debug!(
		existing = existing.len(),
		described = desc.len(),
		missing = missing.clone().count(),
		dropped = dropped.clone().count(),
		creating = creating.clone().count(),
		dropping = dropping.clone().count(),
		"Discovered database columns"
	);

	missing.clone().for_each(|name| {
		debug_warn!("Found undescribed column {name:?} in existing database.");
	});

	dropped
		.clone()
		.map(|desc| desc.name)
		.for_each(|name| {
			debug!("Previously dropped column {name:?} no longer found in database.");
		});

	creating
		.clone()
		.map(|desc| desc.name)
		.for_each(|name| {
			debug!("Creating new column {name:?} not previously found in existing database.");
		});

	dropping
		.clone()
		.map(|desc| desc.name)
		.for_each(|name| {
			warn!(
				"Column {name:?} has been scheduled for deletion. Storage may not appear \
				 reclaimed until further restart or compaction."
			);
		});

	let not_dropped = |desc: &&Descriptor| {
		!dropped
			.clone()
			.any(|dropped| desc.name == dropped.name)
	};

	// RocksDB cannot create column families in read-only or secondary mode.
	let read_only = config.rocksdb.read_only || config.rocksdb.secondary;
	let openable = |desc: &&Descriptor| !read_only || existing.contains(desc.name);

	let dropping = dropping
		.map(|desc| desc.name)
		.map(ToOwned::to_owned)
		.collect();

	let cfnames = desc
		.iter()
		.filter(not_dropped)
		.filter(openable)
		.map(|desc| desc.name)
		.chain(missing.clone());

	let cfds: Vec<_> = desc
		.iter()
		.filter(not_dropped)
		.filter(openable)
		.copied()
		.chain(missing.map(|_| descriptor::IGNORED))
		.zip(cfnames)
		.inspect(|&(desc, name)| {
			assert!(
				desc.ignored || desc.name == name,
				"{name:?} does not match descriptor {:?}",
				desc.name
			);
		})
		.inspect(|&(_, name)| debug!(name, "Described column"))
		.map(|(desc, name)| (desc, name.to_owned()))
		.map(|(desc, name)| Ok((name, cf_options(ctx, db_opts.clone(), &desc)?)))
		.map_ok(|(name, opts)| ColumnFamilyDescriptor::new(name, opts))
		.collect::<Result<_>>()?;

	trace!(?dropping);
	Ok((cfds, dropping))
}

#[implement(Engine)]
#[tracing::instrument(name = "discover", skip_all)]
fn discover_cfs(path: &Path, opts: &Options) -> Result<BTreeSet<String>> {
	Db::list_cf(opts, path)
		.map(|cfs| cfs.into_iter().collect())
		.or_else(|e| {
			let remnants = count_remnants(path);

			remnants
				.eq(&0)
				.then(BTreeSet::new)
				.ok_or_else(|| {
					err!(Database(
						"Found {remnants} database files in {path:?} but no readable manifest: \
						 {e}. Refusing to initialize a new database over existing data; restore \
						 a complete database copy including CURRENT and MANIFEST, or remove the \
						 remnants to start fresh."
					))
				})
		})
}

fn count_remnants(path: &Path) -> usize {
	read_dir(path)
		.into_iter()
		.flatten()
		.filter_map(Result::ok)
		.filter(|entry| entry.file_name().to_str().is_some_and(is_remnant))
		.count()
}

/// Database files a fresh initialization would silently destroy.
pub(super) fn is_remnant(name: &str) -> bool {
	let numbered = |suffix| {
		name.strip_suffix(suffix)
			.is_some_and(|stem| !stem.is_empty() && stem.bytes().all(|b| b.is_ascii_digit()))
	};

	name == "CURRENT" || name.starts_with("MANIFEST-") || numbered(".sst") || numbered(".log")
}
