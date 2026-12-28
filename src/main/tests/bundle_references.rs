#![cfg(test)]

use serde_json::json;
use tuwunel_core::{
	Result,
	ruma::{EventId, OwnedEventId, OwnedRoomId},
};
use tuwunel_service::Services;

use self::{
	account::account,
	cast::{Cast, Written, message, text, write},
	fixture::boot,
	latest_reply::latest_reply,
	lists::{complete, everywhere, redactions, state_parent},
	visibility::{former_member, ignored_root, ignored_sender, sticky_parent},
};

mod client;
mod fixture;

#[path = "client/account.rs"]
mod account;

#[path = "bundling/cast.rs"]
mod cast;

#[path = "bundle_references/chunk.rs"]
mod chunk;

#[expect(dead_code)] // The add-on's text helper is unused here.
#[path = "client/event.rs"]
mod event;

#[path = "client/get.rs"]
mod get;

#[path = "client/history_visibility.rs"]
mod history_visibility;

#[path = "bundle_references/latest_reply.rs"]
mod latest_reply;

#[path = "bundle_references/lists.rs"]
mod lists;

#[expect(dead_code)] // The add-on's invite-and-join helper is unused here.
#[path = "client/membership.rs"]
mod membership;

#[path = "fixture/obligations.rs"]
mod obligations;

#[path = "client/put.rs"]
mod put;

#[path = "client/redact.rs"]
mod redact;

#[path = "bundling/served.rs"]
mod served;

#[path = "sliding_sync/mod.rs"]
mod sliding_sync;

#[path = "client/state.rs"]
mod state;

#[expect(dead_code)] // The add-on's reply helper is unused here.
#[path = "client/thread.rs"]
mod thread;

#[expect(dead_code)] // The add-on's message helper is unused here.
#[path = "timeline/mod.rs"]
mod timeline;

#[path = "bundle_references/visibility.rs"]
mod visibility;

/// How many references of an event this server bundles.
///
/// One event has exactly this many, one more than the list once held.
const LIMIT: u64 = 101;

/// MSC3267: an event lists every reference to it the requester may see.
///
/// Edits are left unbundled, so a list that depends on their setting fails.
#[test]
fn every_visible_reference_is_bundled() -> Result {
	let options = [
		"rooms.relations.bundle_references=true".to_owned(),
		format!("rooms.relations.reference_search_limit={LIMIT}"),
		"client.sync.timeout_min=0".to_owned(),
	];

	boot("bundle-references", options.iter().map(String::as_str), exercise)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	let writer =
		account(services, base, "refwriter", "bundle-refs-writer-token-0123456789").await?;

	let other = account(services, base, "refother", "bundle-refs-other-token-0123456789").await?;

	let reader =
		account(services, base, "refreader", "bundle-refs-reader-token-0123456789").await?;

	let leaver =
		account(services, base, "refleaver", "bundle-refs-leaver-token-0123456789").await?;

	// The reader ignores the other member throughout.
	reader.1.set_ignored(&reader.0, &other.0).await?;

	let cast = Cast { writer, other, reader, leaver };

	complete(&cast).await?;
	everywhere(&cast).await?;
	redactions(&cast).await?;
	state_parent(&cast).await?;
	ignored_sender(&cast).await?;
	former_member(&cast).await?;
	sticky_parent(&cast).await?;
	ignored_root(&cast).await?;
	latest_reply(&cast).await
}

/// A new room with one message of the writer's to refer to.
///
/// `body` is the message's text, which a search can find it by.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn referenced(
	cast: &Cast<'_>,
	body: &str,
) -> Result<(OwnedRoomId, OwnedEventId)> {
	let room = cast.room().await?;
	let parent = write(&cast.writer, &room, text(1, body)).await?;

	Ok((room, parent))
}

pub(crate) fn reference(at: u64, target: &EventId) -> Written<'static> {
	let content = json!({
		"msgtype": "m.text",
		"body": "reference",
		"m.relates_to": { "rel_type": "m.reference", "event_id": target },
	});

	message(at, content)
}
