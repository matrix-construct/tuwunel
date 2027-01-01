//! Tests the bounds of the repair of stored states.
//!
//! An orphan state key short that other keys still claim gets no name of its own,
//! and a snapshot whose rewrite did not take gets its row and digests back.

use tuwunel_core::Result;

use super::{
	super::{Operation, Write, digests, digests_match, transaction},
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

/// A restored snapshot has its row and its digests back as they were.
///
/// The repair restores what it replaced when its write does not read back, which
/// no healthy database shows, so the two writes are made here one by one.
#[tokio::test]
async fn a_restored_snapshot_has_its_row_and_digests_back() -> Result {
	let Some(fixture) = fixture(without_admin_room()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;
	let statehashes = &db["statehash_shortstatehash"];
	let original = diff(1000, &[(12, 101)], &[(21, 102)]);
	let snapshot = diff(0, &[(12, 101)], &[]);
	let keys = [b"first".as_slice(), b"second"];

	insert_diff(db, 2000, &original);

	for digest in keys {
		statehashes.insert(digest, 2000_u64.to_be_bytes());
	}

	let claimed = digests(services, &[2000].into()).await?;
	let digests = claimed[&2000].as_slice();
	let write = Write {
		statehashes,
		statediff: &db["shortstatehash_statediff"],
		id: 2000,
		bytes: &snapshot,
		digests,
		operation: Operation::Publish,
	};

	assert_eq!(digests.len(), 2, "both digests of the state are gathered");
	transaction(db, write).execute();
	assert_original(db, 2000, &snapshot).await?;

	for digest in keys {
		assert_absent(db, "statehash_shortstatehash", digest, "a digest outlives its row").await;
	}

	let undo = Write {
		bytes: &original,
		operation: Operation::Restore,
		..write
	};

	transaction(db, undo).execute();
	assert_original(db, 2000, &original).await?;

	let matched = digests_match(statehashes, digests).await;

	assert!(matches!(matched, Ok(true)), "a digest is not put back");

	Ok(())
}
