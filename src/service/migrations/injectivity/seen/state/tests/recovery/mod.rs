//! Tests the bounds of the repair of stored states.
//!
//! An orphan state key short that other keys still claim gets no name of its own.

use tuwunel_core::Result;

use super::{
	accepted_pdu, assert_absent, assert_original, diff, identities, insert_diff, repaired,
};
use crate::test_utils::{fixture, without_admin_room};

/// An orphan state key short that forward rows still claim is not recovered.
///
/// Its entry's event names a key whose own pair is sound, yet two other keys
/// claim the short, and either row may be the true one.
#[tokio::test]
async fn a_claimed_key_orphan_is_not_recovered() -> Result {
	let Some(fixture) = fixture(without_admin_room()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;
	let orphan = diff(0, &[(30, 101)], &[]);

	identities(db);
	accepted_pdu(db, 101, "m.room.name");
	insert_diff(db, 1000, &orphan);

	for claimant in [b"m.room.extra\xff", b"m.room.other\xff"] {
		db["statekey_shortstatekey"].insert(claimant, 30_u64.to_be_bytes());
	}

	let (states, _) = repaired(services).await?;

	assert_absent(
		db,
		"shortstatekey_statekey",
		&30_u64.to_be_bytes(),
		"a claimed short is given another key",
	)
	.await;

	assert!(states.unfinished.contains(&1000), "its state is reported repaired");
	assert_original(db, 1000, &orphan).await?;

	Ok(())
}
