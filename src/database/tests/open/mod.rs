use std::path::Path;

use rocksdb::{DB, Options};
use tuwunel_core::Result;

use super::{config_at, database_path, new_server, open_at};
use crate::{Database, or_else};

#[tokio::test]
async fn families_found_before_open_are_kept() -> Result {
	let path = database_path("existed");
	let db = open_at(&path, &["fresh"]).await?;
	let existed = db.engine.existed_before_open("global");

	drop(db);
	let dropped = drop_family(&path, "shortstatehash_statediff");

	// Reopened even after a failure, so the database is removed when it closes.
	let db = open_at(&path, &["cleanup"]).await?;
	let engine = &db.engine;

	dropped?;
	assert!(!existed, "a family this open created did not exist before it");
	assert!(engine.existed_before_open("global"), "a family found at open existed before it");

	assert!(
		!engine.existed_before_open("shortstatehash_statediff"),
		"a family lost before the open did not exist before it"
	);

	assert!(
		engine.has_cf("shortstatehash_statediff"),
		"the writable open created the lost family empty"
	);

	Ok(())
}

#[tokio::test]
async fn families_a_repair_left_out_read_as_found() -> Result {
	let path = database_path("existed-repair");
	let db = open_at(&path, &["fresh"]).await?;

	// Only a family with a table file outlives the repair.
	db.get("global")?.insert(b"key", b"value");
	let flushed = db.engine.sort();

	drop(db);

	let config = config_at(&path, &["cleanup"]).merge(("rocksdb.repair", true));
	let db = Database::open(&new_server(&config)?).await?;
	let engine = &db.engine;

	flushed?;
	assert!(
		engine.existed_before_open("global"),
		"a family the repair kept existed before the open"
	);

	assert!(
		engine.existed_before_open("shortstatehash_statediff"),
		"a family the repair left out existed before it"
	);

	assert!(
		engine.has_cf("shortstatehash_statediff"),
		"the writable open created the family the repair left out"
	);

	Ok(())
}

/// Drops one column family from a closed database, as an older build's loss
/// would leave it.
///
/// The database opens through RocksDB directly: a writable open through the
/// engine creates every live family it describes and does not find.
fn drop_family(path: &Path, name: &str) -> Result {
	let opts = Options::default();
	let names = DB::list_cf(&opts, path).or_else(or_else)?;
	let db = DB::open_cf(&opts, path, names).or_else(or_else)?;

	db.drop_cf(name).or_else(or_else)
}
