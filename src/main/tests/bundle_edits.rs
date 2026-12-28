#![cfg(test)]

use serde_json::{Value, json};
use tuwunel_core::{Result, ruma::EventId};
use tuwunel_service::Services;

use self::{
	account::account,
	cast::{Cast, Written, message, reply, text, write},
	fixture::boot,
	order::{redactions, ties},
	sections::{complete, just_joined, left_complete},
	thread_edit::latest_reply,
	validity::{encrypted, invalid_edits, originals},
	visibility::{erased_sender, former_member, ignored_sender, sticky_original},
};

mod client;
mod fixture;

#[path = "bundling/cast.rs"]
mod cast;

#[path = "client/account.rs"]
mod account;

#[expect(dead_code)] // The add-on's text helper is unused here.
#[path = "client/event.rs"]
mod event;

#[path = "client/get.rs"]
mod get;

#[path = "client/history_visibility.rs"]
mod history_visibility;

#[expect(dead_code)] // The add-on's invite-and-join helper is unused here.
#[path = "client/membership.rs"]
mod membership;

#[path = "fixture/obligations.rs"]
mod obligations;

#[path = "bundle_edits/order.rs"]
mod order;

#[path = "bundle_edits/paths.rs"]
mod paths;

#[path = "client/put.rs"]
mod put;

#[path = "client/redact.rs"]
mod redact;

#[path = "bundle_edits/sections.rs"]
mod sections;

#[path = "bundling/served.rs"]
mod served;

#[path = "sliding_sync/mod.rs"]
mod sliding_sync;

#[path = "client/state.rs"]
mod state;

#[expect(dead_code)] // The add-on's reply helper is unused here.
#[path = "client/thread.rs"]
mod thread;

#[path = "bundle_edits/thread_edit.rs"]
mod thread_edit;

#[expect(dead_code)] // The add-on's message helper is unused here.
#[path = "timeline/mod.rs"]
mod timeline;

#[path = "bundle_edits/validity.rs"]
mod validity;

#[path = "bundle_edits/visibility.rs"]
mod visibility;

/// How many of an event's newest edits this server reads.
///
/// One original has its only valid edit exactly this deep, and another a row
/// deeper.
const LIMIT: u64 = 6;

/// MSC3925: the edit bundled on an event is its newest valid one, whole, and
/// one the requester may see.
///
/// The search limit is set low enough for a test to write past it.
#[test]
fn newest_valid_visible_edit_is_bundled() -> Result {
	let options = [
		"rooms.relations.bundle_edits=true".to_owned(),
		format!("rooms.relations.edit_search_limit={LIMIT}"),
		"client.sync.timeout_min=0".to_owned(),
	];

	boot("bundle-edits", options.iter().map(String::as_str), exercise)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	let writer =
		account(services, base, "editwriter", "bundle-edits-writer-token-0123456789").await?;

	let other =
		account(services, base, "editother", "bundle-edits-other-token-0123456789").await?;

	let reader =
		account(services, base, "editreader", "bundle-edits-reader-token-0123456789").await?;

	let leaver =
		account(services, base, "editleaver", "bundle-edits-leaver-token-0123456789").await?;

	let cast = Cast { writer, other, reader, leaver };

	invalid_edits(&cast).await?;
	encrypted(&cast).await?;
	originals(&cast).await?;
	ties(&cast).await?;
	redactions(&cast).await?;
	latest_reply(&cast).await?;
	complete(&cast).await?;
	just_joined(&cast).await?;
	left_complete(&cast).await?;
	former_member(&cast).await?;
	sticky_original(&cast).await?;
	ignored_sender(&cast).await?;

	// Last, since it erases the writer.
	erased_sender(&cast).await
}

pub(crate) fn edit(at: u64, target: &EventId) -> Written<'static> {
	message(at, edit_content(target))
}

pub(crate) fn edit_content(target: &EventId) -> Value {
	json!({
		"msgtype": "m.text",
		"body": "* edited",
		"m.new_content": { "msgtype": "m.text", "body": "edited" },
		"m.relates_to": { "rel_type": "m.replace", "event_id": target },
	})
}
