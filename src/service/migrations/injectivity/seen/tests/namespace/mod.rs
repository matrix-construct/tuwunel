//! The injectivity record and the superseded repair's settlement live in
//! `stepid_marker` once a database's markers are namespaced.
//!
//! There the record carries its class byte before the outcome, and the
//! settlement reads only that column.

use tuwunel_core::{Result, config::Figment};

use super::{
	CACHE_CLEARED, MARKER, Outcome, SUPERSEDED, assert_absent, fixture, marker_payload,
	settled_before, stamp,
};

#[tokio::test]
async fn record_and_settlement_read_the_namespace() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let db = &fixture.services.db;
	let (global, namespaced) = (&db["global"], &db["stepid_marker"]);

	global.insert(b"marker_layout", [1]);
	assert_eq!(stamp(db).await, Some(Outcome::clean()));

	let stored = namespaced.get(MARKER.name).await?;
	let (class, record) = stored
		.split_first()
		.expect("the record carries its class");

	assert_eq!(*class, 1, "the record leads with its class");
	assert_eq!(Outcome::decode(record), Some(Outcome::clean()));
	assert_eq!(marker_payload(db, MARKER).await?.as_deref(), Some(record));
	assert_absent(db, "global", MARKER.name, "a namespaced record writes nothing loose").await;

	namespaced.remove(MARKER.name);
	namespaced.insert(SUPERSEDED.name, [1]);
	namespaced.insert(CACHE_CLEARED.name, [1]);
	assert!(settled_before(db).await, "the namespaced settlement holds");

	namespaced.insert(SUPERSEDED.name, b"\x01declined");
	assert!(!settled_before(db).await, "a namespaced decline record is not settled");

	namespaced.remove(SUPERSEDED.name);
	global.insert(SUPERSEDED.name, []);
	assert!(!settled_before(db).await, "a loose settlement is ignored once namespaced");

	namespaced.insert(CACHE_CLEARED.name, []);
	assert!(
		marker_payload(db, CACHE_CLEARED).await.is_err(),
		"a namespaced record without its class byte refuses"
	);

	Ok(())
}
