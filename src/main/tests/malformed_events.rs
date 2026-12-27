//! Events a client gets wrong are refused, or put right, before they are sent.
//!
//! Each case reads the event the server stored, or checks that it stored none.

#![cfg(test)]

use serde_json::{Value, to_value};
use tuwunel_core::{
	Result,
	ruma::{CanonicalJsonObject, EventId, OwnedUserId},
};
use tuwunel_service::Services;

use self::{
	client::{Client, register},
	contents::contents,
	creators::creators,
	decimals::decimals,
	fixture::boot,
	levels::levels,
	messages::messages,
	redactions::redactions,
};

mod client;
mod fixture;
mod room_state;

#[path = "client/answered.rs"]
mod answered;

#[path = "malformed_events/contents.rs"]
mod contents;

#[path = "malformed_events/creators.rs"]
mod creators;

#[path = "malformed_events/decimals.rs"]
mod decimals;

#[path = "client/event.rs"]
mod event;

#[path = "client/get.rs"]
mod get;

#[path = "fixture/latest.rs"]
mod latest;

#[path = "malformed_events/levels.rs"]
mod levels;

#[path = "malformed_events/messages.rs"]
mod messages;

#[path = "client/put.rs"]
mod put;

#[path = "client/redact.rs"]
mod redact;

#[path = "malformed_events/redactions.rs"]
mod redactions;

#[path = "client/refused.rs"]
mod refused;

#[path = "client/room_event.rs"]
mod room_event;

#[path = "fixture/sign.rs"]
mod sign;

#[path = "client/state.rs"]
mod state;

const QUIET: &str = "logging.enable=false";
const ALICE: (&str, &str) = ("alice", "malformed-events-alice-access-token-0000");
const BOB: (&str, &str) = ("bob", "malformed-events-bob-access-token-000000");

#[test]
fn a_bad_list_of_creators_is_refused_only_where_it_counts() -> Result {
	boot("malformed-creators", [QUIET], creators)
}

#[test]
fn content_that_is_no_object_is_refused() -> Result {
	boot("malformed-contents", [QUIET], contents)
}

#[test]
fn levels_written_as_strings_are_stored_as_integers() -> Result {
	let default = r#"rooms.default_power_level_content_override={invite="25"}"#;

	boot("malformed-levels", [QUIET, default], levels)
}

#[test]
fn a_redaction_names_its_target_where_its_room_version_does() -> Result {
	boot("malformed-redactions", [QUIET], redactions)
}

#[test]
fn a_decimal_is_refused_as_bad_json() -> Result { boot("malformed-decimals", [QUIET], decimals) }

#[test]
fn a_message_without_its_required_text_is_refused() -> Result {
	boot("malformed-messages", [QUIET], messages)
}

/// Registers a user of this server and returns its ID beside its client.
///
/// `ALICE` and `BOB` each supply a localpart and an access token.
#[tracing::instrument(level = "debug", skip_all)]
async fn signed_in<'a>(
	services: &'a Services,
	base: &'a str,
	(localpart, token): (&str, &'a str),
) -> Result<(OwnedUserId, Client<'a>)> {
	let user_id = register(services, localpart, token).await?;

	Ok((user_id, Client { services, base, token }))
}

#[tracing::instrument(level = "debug", skip(services))]
async fn stored(services: &Services, event_id: &EventId) -> Result<Value> {
	let event: CanonicalJsonObject = services.timeline.get_pdu_json(event_id).await?;

	Ok(to_value(event)?)
}
