//! The files that hold a column's rows on disk.
//!
//! Only a binary declaring it by path compiles it, so the boot fixture's other
//! binaries stay free of its dead code.

use std::{
	fs::OpenOptions,
	os::unix::fs::FileExt,
	path::{Path, PathBuf},
};

use tuwunel_core::{Result, itertools::Itertools};
use tuwunel_service::Services;

/// A table file: its path, and the size in bytes the storage engine records.
///
/// The engine keeps the file open, so what is written to the path is what its
/// next read gets.
pub(crate) type Table = Result<(PathBuf, usize)>;

/// Lists a column's table files.
///
/// The column's rows are flushed to its files first, and running compactions
/// end, so the list names every file a read can reach.
pub(crate) fn tables(services: &Services, column: &str) -> Result<impl Iterator<Item = Table>> {
	let engine = &services.db.engine;

	services.db[column].sort()?;
	engine.wait_compactions_blocking()?;

	let tables = engine
		.file_list()
		.filter_ok(move |file| file.column_family_name == column)
		.map_ok(|file| {
			let table = Path::new(&file.directory).join(file.name.trim_start_matches('/'));

			(table, file.size)
		});

	Ok(tables)
}

/// Overwrites part of a table file in place.
///
/// The storage engine holds the file open, so it is neither truncated nor
/// replaced.
pub(crate) fn overwrite_at(table: &Path, offset: u64, bytes: &[u8]) -> Result {
	OpenOptions::new()
		.write(true)
		.open(table)?
		.write_all_at(bytes, offset)?;

	Ok(())
}
