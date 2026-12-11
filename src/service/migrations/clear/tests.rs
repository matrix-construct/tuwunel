use tuwunel_core::{Result, config::Figment};

use super::{clear_column, emptied};
use crate::test_utils::{caught, fixture};

const COLUMN: &str = "roomid_spacehierarchy";

#[tokio::test]
async fn a_cleared_column_reads_empty() -> Result {
	let Some(fixture) = fixture(Figment::new().merge(("admin.room.create", false))).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let map = &services.db[COLUMN];

	map.insert(b"!a:localhost", b"summary");
	map.insert(b"!b:localhost", b"summary");

	let held = caught(emptied(map, COLUMN)).await;

	assert!(
		held.as_ref()
			.is_err_and(|error| error.contains(COLUMN) && error.contains("still holds rows")),
		"a row left behind refuses: {held:?}"
	);

	clear_column(services, COLUMN).await?;

	assert!(map.is_empty().await?, "the clear deletes every row");
	assert_eq!(caught(emptied(map, COLUMN)).await, Ok(()), "an empty column passes");

	Ok(())
}
