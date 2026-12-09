use tuwunel_core::{Result, config::Figment};
use tuwunel_database::Map;

use crate::test_utils::fixture;

#[tokio::test]
async fn binds_its_four_maps() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let db = &fixture.services.manifold.db;
	let maps: [&Map; 4] = [
		&db.roomcellposition_shorteventid,
		&db.roomgroupcellposition_shorteventid,
		&db.roomposition_changedcells,
		&db.shortstatehash_statemeta,
	];

	let names = maps.map(Map::name);

	assert_eq!(
		names,
		[
			"roomcellposition_shorteventid",
			"roomgroupcellposition_shorteventid",
			"roomposition_changedcells",
			"shortstatehash_statemeta",
		],
		"each field binds the map it is named for",
	);

	Ok(())
}
