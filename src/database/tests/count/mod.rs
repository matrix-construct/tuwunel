use tuwunel_core::Result;

use super::open_database;

#[tokio::test]
async fn is_empty_reads_a_cleared_column_as_empty() -> Result {
	let database = open_database("is-empty").await?;
	let map = database.get("presenceid_presence")?;
	let empty_at_open = map.is_empty().await?;

	map.insert(b"key", b"value");
	let empty_after_insert = map.is_empty().await?;

	// The delete then leaves a tombstone over a row in a table file.
	database.engine.sort()?;
	map.remove(b"key");
	let empty_after_delete = map.is_empty().await?;

	assert!(empty_at_open, "a new column holds no row");
	assert!(!empty_after_insert, "a column holding a row is not empty");
	assert!(empty_after_delete, "a column whose only row was deleted is empty");

	drop(database);

	Ok(())
}
