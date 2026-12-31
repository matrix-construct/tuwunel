//! The schema check's view of the marker namespace.

use tuwunel_core::{Result, config::Figment};

use super::run;
use crate::{
	migrations::{
		FIX_PDU_MISSING_ROOM_ID, IMPORTED_CONDUIT_KNOCKS, fresh, legacy_fresh, markers::translate,
	},
	test_utils::fixture,
};

#[tokio::test]
async fn schema_reports_unknown_and_stranded_markers() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let (services, db) = (&fixture.services, &fixture.services.db);

	fresh(services).await?;
	translate(db, db.txn()).await?.try_execute()?;
	db["stepid_marker"].insert("newer_compatible", [1]);
	db["global"].insert(FIX_PDU_MISSING_ROOM_ID.name, []);

	let counts = run(services, "schema").await?.counts;

	assert_eq!(counts.get("unknown-marker"), Some(&1), "{counts:?}");
	assert_eq!(counts.get("loose-marker"), Some(&1), "{counts:?}");
	assert_eq!(counts.get("pending-migration"), None, "{counts:?}");

	Ok(())
}

#[tokio::test]
async fn schema_ignores_the_column_without_the_switch() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	// Without the switch the store's loose markers are where they belong, not stranded.
	legacy_fresh(services).await?;
	services.db["stepid_marker"].insert("newer_compatible", [1]);

	let counts = run(services, "schema").await?.counts;

	assert_eq!(counts.get("unknown-marker"), None, "{counts:?}");
	assert_eq!(counts.get("loose-marker"), None, "{counts:?}");

	Ok(())
}

#[tokio::test]
async fn schema_knows_a_foreign_gated_marker() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let (services, db) = (&fixture.services, &fixture.services.db);

	fresh(services).await?;
	translate(db, db.txn()).await?.try_execute()?;
	db["stepid_marker"].insert(IMPORTED_CONDUIT_KNOCKS.name, [1]);

	let counts = run(services, "schema").await?.counts;

	assert_eq!(counts.get("unknown-marker"), None, "{counts:?}");

	Ok(())
}

fn config() -> Figment { Figment::new().merge(("admin.room.create", false)) }
