//! Tests the digest mapping against seeded rows.
//!
//! A mapping that does not decode, whether found by the first read or by the
//! read under the digest's lock, returns its error and mints no identifier.

use std::iter::once;

use tuwunel_core::{
	Result,
	config::Figment,
	utils::{calculate_hash, hash::sha256::Digest},
};

use super::ShortStateHash;
use crate::{
	Services,
	test_utils::{fixture, released_after},
};

const UNREADABLE: &[u8] = b"bad";

#[tokio::test]
async fn an_unreadable_digest_mapping_returns_its_error() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let digest = calculate_hash(once("unreadable"));

	services.db["statehash_shortstatehash"].insert(&digest, UNREADABLE);

	let count = services.globals.current_count();
	let created = services
		.short
		.get_or_create_shortstatehash(&digest, |_, _| Ok(()))
		.await;

	assert_refused(services, &digest, count, created).await
}

/// The creator returns the locked read's error even when its first lookup found
/// no mapping.
///
/// The row turns unreadable while the creator waits on the digest's lock.
#[tokio::test]
async fn a_digest_mapping_unreadable_under_the_lock_returns_its_error() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let digest = calculate_hash(once("raced"));
	let mappings = &services.db["statehash_shortstatehash"];
	let lock = services
		.short
		.creating
		.shortstatehash
		.lock(&digest)
		.await;

	let count = services.globals.current_count();
	let written_meanwhile = async { mappings.insert(&digest, UNREADABLE) };
	let creating = services
		.short
		.get_or_create_shortstatehash(&digest, |_, _| Ok(()));

	let created = released_after(lock, written_meanwhile, creating).await;

	assert_refused(services, &digest, count, created).await
}

async fn assert_refused(
	services: &Services,
	digest: &Digest,
	count: u64,
	created: Result<(ShortStateHash, bool)>,
) -> Result {
	let row = services.db["statehash_shortstatehash"]
		.get(digest)
		.await?;

	let unreadable = services
		.short
		.get_shortstatehash(digest)
		.await
		.expect_err("the row must be unreadable");

	let refused = created.expect_err("the creator must be refused");

	assert_eq!(refused.to_string(), unreadable.to_string(), "the read's error");
	assert_eq!(&*row, UNREADABLE, "the row unchanged");
	assert_eq!(services.globals.current_count(), count, "and no identifier minted");

	Ok(())
}
