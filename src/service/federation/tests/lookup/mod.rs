//! Tests what a client's lookup leaves in the peer-reachability store.
//!
//! Clients look up any name, even an incomplete one, whatever the peer's
//! backoff. A failed lookup must not hold back other traffic.

use ruma::{room_alias_id, user_id};
use tuwunel_core::Result;

use crate::test_utils::{asked, fixture, loopback};

/// A client's lookup at a server that does not answer records no failure.
///
/// Such a name may never have been a server's.
#[tokio::test]
async fn a_client_lookup_records_no_failure() -> Result {
	let Some(fixture) = fixture(loopback()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	services
		.profile
		.fetch_remote_profile(user_id!("@user:127.0.0.1:1"))
		.await?;

	services
		.alias
		.resolve_alias(room_alias_id!("#room:127.0.0.1:2"))
		.await
		.expect_err("nothing listens on port 2");

	assert!(!asked(services, "127.0.0.1:1").await?, "the profile lookup recorded a failure");
	assert!(!asked(services, "127.0.0.1:2").await?, "the alias lookup recorded a failure");

	Ok(())
}
