use tuwunel_core::Result;

use super::clear;
use crate::{migrations::manifold::tests::config, test_utils::fixture};

const STATE_MAPS: [&str; 4] = [
	"roomcellposition_shorteventid",
	"roomgroupcellposition_shorteventid",
	"roomposition_changedcells",
	META,
];

const META: &str = "shortstatehash_statemeta";

// A group tail row's key: a position, then one byte past every version key.
const TAIL: [u8; 9] = [0, 0, 0, 0, 0, 0, 0, 7, 0xFF];

#[tokio::test]
async fn clear_empties_every_state_map() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;

	for map in STATE_MAPS {
		db[map].insert(b"planted", b"row");
	}

	db[META].insert(&TAIL, [1_u8]);

	clear(services).await?;

	for map in STATE_MAPS {
		assert!(db[map].is_empty().await?, "{map} holds no row after the clear");
	}

	Ok(())
}
