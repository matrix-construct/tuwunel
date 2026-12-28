#![cfg(test)]

use futures::{StreamExt, TryStreamExt, stream::iter};
use serde_json::{Value, json, value::to_raw_value};
use tuwunel_core::{
	Result, implement,
	ruma::{
		EventId, MilliSecondsSinceUnixEpoch, OwnedEventId, OwnedRoomId, OwnedUserId, RoomId, UInt,
	},
};
use tuwunel_matrix::pdu::PduBuilder;
use tuwunel_service::Services;

use self::{
	account::account,
	client::Client,
	fixture::boot,
	order::{redactions, ties},
	thread_edit::latest_reply,
	timeline::append_pdu,
	validity::{encrypted, invalid_edits, originals},
	visibility::{erased_sender, former_member, ignored_sender, sticky_original},
};

mod client;
mod fixture;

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

/// The timestamp the first event of a room is written at.
///
/// Every later one gets its own offset from it, since two events written by the
/// clock can share a millisecond and pass for a tie.
const EPOCH: u64 = 1_700_000_000_000;

/// How many of an event's newest edits this server reads.
///
/// One original has its only valid edit exactly this deep, and another a row
/// deeper.
const LIMIT: u64 = 6;

/// The users of every test room, each on its own device.
///
/// The writer creates the rooms and the other three join them.
pub(crate) struct Cast<'a> {
	/// Creates every room and writes the originals.
	pub(crate) writer: (OwnedUserId, Client<'a>),

	/// Another member, whose edits of the writer's events never count.
	pub(crate) other: (OwnedUserId, Client<'a>),

	/// A member who only reads.
	pub(crate) reader: (OwnedUserId, Client<'a>),

	/// A member who leaves before the last edits.
	pub(crate) leaver: (OwnedUserId, Client<'a>),
}

/// An event to write.
///
/// `at` is its offset in milliseconds from [`EPOCH`].
pub(crate) struct Written<'a> {
	pub(crate) kind: &'a str,
	pub(crate) state_key: Option<&'a str>,
	pub(crate) at: u64,
	pub(crate) content: Value,
}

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
	former_member(&cast).await?;
	sticky_original(&cast).await?;
	ignored_sender(&cast).await?;

	// Last, since it erases the writer.
	erased_sender(&cast).await
}

#[implement(Cast, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn room(&self) -> Result<OwnedRoomId> {
	let room = self
		.writer
		.1
		.create_room(&json!({ "preset": "public_chat" }))
		.await?;

	iter([&self.other, &self.reader, &self.leaver])
		.map(Ok)
		.try_for_each(async |(_, client)| client.act(&room, "join").await)
		.await?;

	Ok(room)
}

/// Writes an event into a room as one user, at the time it names.
///
/// It goes through the timeline service, since a client can choose neither the
/// timestamp nor a state key on a message.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn write(
	(user_id, client): &(OwnedUserId, Client<'_>),
	room: &RoomId,
	Written { kind, state_key, at: offset, content }: Written<'_>,
) -> Result<OwnedEventId> {
	let builder = PduBuilder {
		event_type: kind.into(),
		content: to_raw_value(&content)?.into(),
		state_key: state_key.map(Into::into),
		timestamp: Some(at(offset)),
		..PduBuilder::default()
	};

	append_pdu(client.services, user_id, room, builder).await
}

fn at(offset: u64) -> MilliSecondsSinceUnixEpoch {
	let millis = EPOCH.saturating_add(offset);

	MilliSecondsSinceUnixEpoch(UInt::new_saturating(millis))
}

pub(crate) fn text(at: u64, body: &str) -> Written<'static> {
	message(at, json!({ "msgtype": "m.text", "body": body }))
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

pub(crate) fn reply(at: u64, body: &str, root: &EventId) -> Written<'static> {
	let content = json!({
		"msgtype": "m.text",
		"body": body,
		"m.relates_to": { "rel_type": "m.thread", "event_id": root },
	});

	message(at, content)
}

pub(crate) fn message(at: u64, content: Value) -> Written<'static> {
	Written {
		kind: "m.room.message",
		state_key: None,
		at,
		content,
	}
}
