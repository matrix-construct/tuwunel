//! Events a client gets wrong are refused, or put right, before they are sent.
//!
//! Each case reads the event the server stored, or checks that it stored none.

#![cfg(test)]

use tuwunel_core::{Result, ruma::OwnedUserId};
use tuwunel_service::Services;

use self::{
	client::{Client, register},
	creators::creators,
	fixture::boot,
};

mod client;
mod fixture;

#[path = "client/answered.rs"]
mod answered;

#[path = "malformed_events/creators.rs"]
mod creators;

#[path = "client/event.rs"]
mod event;

#[path = "client/get.rs"]
mod get;

#[path = "client/put.rs"]
mod put;

#[path = "client/refused.rs"]
mod refused;

const QUIET: &str = "logging.enable=false";
const ALICE: (&str, &str) = ("alice", "malformed-events-alice-access-token-0000");

#[test]
fn a_bad_list_of_creators_is_refused_only_where_it_counts() -> Result {
	boot("malformed-creators", [QUIET], creators)
}

/// Registers a user of this server and returns its ID beside its client.
///
/// `ALICE` supplies a localpart and an access token.
#[tracing::instrument(level = "debug", skip_all)]
async fn signed_in<'a>(
	services: &'a Services,
	base: &'a str,
	(localpart, token): (&str, &'a str),
) -> Result<(OwnedUserId, Client<'a>)> {
	let user_id = register(services, localpart, token).await?;

	Ok((user_id, Client { services, base, token }))
}
