#![cfg(test)]

use futures::TryFutureExt;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use tuwunel_core::{
	Config, Result,
	ruma::{EventId, RoomId, TransactionId, UserId},
};
use tuwunel_service::{
	Services,
	transaction_ids::{ClientTxn, RoomScope, RoomTxn},
	users::NewDevice,
};

use self::{
	client::{Client, field, register},
	client_txn::record_client_txn,
	config::amend,
	damaged_root::{DAMAGED_ROOT, THREAD_ERROR, damage_root},
	fixture::boot,
	latest::latest,
	obligations::drained,
	refused::refused,
};

mod client;
mod fixture;

#[path = "client/answered.rs"]
mod answered;

#[path = "fixture/damaged_root.rs"]
mod damaged_root;

#[path = "client/refused.rs"]
mod refused;

#[path = "client/event.rs"]
mod event;

#[path = "client/get.rs"]
mod get;

#[path = "fixture/client_txn.rs"]
mod client_txn;

#[path = "fixture/config.rs"]
mod config;

#[path = "fixture/latest.rs"]
mod latest;

#[expect(dead_code)] // Only the self-membership action is used from the add-on.
#[path = "client/membership.rs"]
mod membership;

#[path = "fixture/obligations.rs"]
mod obligations;

#[path = "client/put.rs"]
mod put;

#[path = "client/redact.rs"]
mod redact;

#[path = "client/room_event.rs"]
mod room_event;

const TOKEN: &str = "redact-transaction-ids-author-token-0";
const SECOND_TOKEN: &str = "redact-transaction-ids-author-token-1";
const MEMBER_TOKEN: &str = "redact-transaction-ids-member-token-0";
const OUTSIDER_TOKEN: &str = "redact-transaction-ids-outsider-token-0";

/// The unsigned key recording the sending device.
///
/// No reply may carry it, not even one to the device it names.
const SENDER_DEVICE: &str = "org.tuwunel.device_id";

const UNREDACTED: &str = "fi.mau.msc2815.include_unredacted_content";
const CONTENT_DELETED: &str = "FI.MAU.MSC2815_UNREDACTED_CONTENT_DELETED";
const STICKY_MS: &str = "org.matrix.msc4354.sticky_duration_ms";

// The redaction and the later send share this transaction ID on purpose.
const TXN_ID: &str = "redact";

#[test]
fn redaction_retries_return_the_first_redaction() -> Result {
	boot("redact-transaction-ids", ["logging.enable=false"], exercise)
}

#[test]
fn transaction_ids_reach_only_their_sender() -> Result {
	boot("transaction-ids-sender", ["logging.enable=false"], readers)
}

#[test]
fn send_retries_answer_their_first_event() -> Result {
	boot("send-transaction-ids", ["logging.enable=false"], sends)
}

async fn exercise(services: &Services, base: &str) -> Result {
	register(services, "author", TOKEN).await?;

	let client = Client { services, base, token: TOKEN };
	let room = client.create_room(&json!({})).await?;
	let target = client
		.send_text(&room, "target", "target")
		.await?;

	let other = client.send_text(&room, "other", "other").await?;

	let first = client.redact(&room, &target, TXN_ID).await?;
	let retry = client.redact(&room, &target, TXN_ID).await?;

	assert_eq!(retry, first, "the retry returned another redaction");
	assert_eq!(latest(services, &room).await?, first, "the retry appended an event");

	let event = client.event(&room, &first).await?;

	assert_eq!(event["unsigned"]["transaction_id"], TXN_ID, "{event}");

	let retargeted = client.redact(&room, &other, TXN_ID).await?;

	assert_ne!(retargeted, first, "another target reused the redaction");
	assert_eq!(latest(services, &room).await?, retargeted, "another target appended nothing");

	let again = client.redact(&room, &target, "again").await?;

	assert_ne!(again, first, "a new transaction reused the redaction");
	assert_eq!(latest(services, &room).await?, again, "a new transaction appended nothing");

	let message = client.send_text(&room, TXN_ID, "message").await?;

	assert_ne!(message, first, "a send reused the redaction's transaction");
	assert_eq!(latest(services, &room).await?, message, "the send appended nothing");

	let resent = client.send_text(&room, TXN_ID, "message").await?;

	assert_eq!(resent, message, "the send retry returned another event");
	assert_eq!(latest(services, &room).await?, message, "the send retry appended an event");

	let event = client.event(&room, &message).await?;

	assert_eq!(event["unsigned"]["transaction_id"], TXN_ID, "{event}");

	// A retry is recognised before the server's policy, which has changed since.
	amend(services, |mut config: Config| {
		config.rooms.redaction.disable_local = true;
		config
	})?;

	let retry = client.redact(&room, &target, TXN_ID).await?;
	let path = format!("rooms/{room}/redact/{other}/refused");

	assert_eq!(retry, first, "the retry was judged as a new redaction");

	forbidden(&client, &path, &json!({}), "M_FORBIDDEN").await
}

async fn readers(services: &Services, base: &str) -> Result {
	let author_id = register(services, "author", TOKEN).await?;

	let member_id = register(services, "member", MEMBER_TOKEN).await?;

	register(services, "outsider", OUTSIDER_TOKEN).await?;

	let second_device = NewDevice {
		access_token: Some(SECOND_TOKEN),
		..Default::default()
	};

	services
		.users
		.create_device(&author_id, second_device)
		.await?;

	let author = Client { services, base, token: TOKEN };
	let second = Client { services, base, token: SECOND_TOKEN };
	let member = Client { services, base, token: MEMBER_TOKEN };
	let outsider = Client { services, base, token: OUTSIDER_TOKEN };
	let room = author
		.create_room(&json!({"preset": "public_chat"}))
		.await?;

	member.act(&room, "join").await?;

	let message = author
		.send_text(&room, "message-txn", "message")
		.await?;

	let target = author
		.send_text(&room, "target-txn", "target")
		.await?;

	let redaction = author
		.redact(&room, &target, "redaction-txn")
		.await?;

	original_reaches_only_a_moderator(&author, &member, &room, &target).await?;
	redacted_event_is_unknown_to_an_outsider(&outsider, &room, &target).await?;
	services.retention.purge_original(&target);
	lost_original_is_answered_as_deleted(&author, &member, &room, &target).await?;
	redacted_event_is_unknown_to_an_outsider(&outsider, &room, &target).await?;
	unreadable_original_is_a_server_error(&author, &room, &target).await?;

	for (event_id, txn) in [(&message, "message-txn"), (&redaction, "redaction-txn")] {
		let context = format!("rooms/{room}/context/{event_id}");

		let event = author.event(&room, event_id).await?;

		assert_eq!(event["unsigned"]["transaction_id"], txn, "{event}");
		assert_unmarked(&event);

		let reply = author.get(&context).await?;

		assert_eq!(reply["event"]["unsigned"]["transaction_id"], txn, "{reply}");
		assert_unmarked(&reply);

		for reader in [&second, &member] {
			let event = reader.event(&room, event_id).await?;

			assert_stripped(&event, &event, event_id);

			let reply = reader.get(&context).await?;

			assert_stripped(&reply, &reply["event"], event_id);
		}
	}

	// A send can return before the runner commits its search rows.
	drained(services).await;

	let search = json!({"search_categories": {"room_events": {"search_term": "message"}}});
	let hit =
		|reply: &Value| reply["search_categories"]["room_events"]["results"][0]["result"].clone();

	let reply = author.post("search", &search).await?;

	let found = hit(&reply);

	assert_eq!(found["unsigned"]["transaction_id"], "message-txn", "{reply}");
	assert_unmarked(&reply);
	assert_aged(&found);

	for reader in [&second, &member] {
		let reply = reader.post("search", &search).await?;
		let found = hit(&reply);

		assert_stripped(&reply, &found, &message);
		assert_aged(&found);
	}

	let reply = member.get("notifications").await?;

	let notified = &reply["notifications"][0]["event"];

	assert_stripped(&reply, notified, &message);
	assert_aged(notified);

	let reply = synced(&author, &author_id).await?;

	assert!(reply.to_string().contains("message-txn"), "{reply}");
	assert_unmarked(&reply);

	let reply = synced(&second, &author_id).await?;
	let text = reply.to_string();

	assert!(text.contains(message.as_str()), "{reply}");
	assert!(!text.contains("transaction_id"), "{reply}");
	assert_unmarked(&reply);

	push_rules_see_no_marker(&author, &member, &room).await?;
	ignored_sticky_original_is_refused(&author, &author_id, &member, &member_id, &room).await
}

/// The retained original of a redacted event reaches only a moderator (MSC2815).
///
/// The member shares the room and sees the redacted event, so the redact level
/// alone separates the two answers.
#[tracing::instrument(level = "debug", skip_all)]
async fn original_reaches_only_a_moderator(
	author: &Client<'_>,
	member: &Client<'_>,
	room: &RoomId,
	target: &EventId,
) -> Result {
	let path = format!("rooms/{room}/event/{target}?{UNREDACTED}=true");
	let original = author.get(&path).await?;

	assert_eq!(original["content"]["body"], "target", "not the original: {original}");

	event_refused(member, room, target.as_str(), true, StatusCode::FORBIDDEN, "M_FORBIDDEN")
		.map_ok(drop)
		.await
}

/// A user outside the room is answered as if the redacted event did not exist.
///
/// The reply is the one an unknown ID gets, whether or not the request asks for
/// the original, so neither tells them that the ID names an event.
#[tracing::instrument(level = "debug", skip_all)]
async fn redacted_event_is_unknown_to_an_outsider(
	outsider: &Client<'_>,
	room: &RoomId,
	target: &EventId,
) -> Result {
	let not_found = async |event: &str, original: bool| {
		event_refused(outsider, room, event, original, StatusCode::NOT_FOUND, "M_NOT_FOUND").await
	};

	let unknown = not_found("$unknown", true).await?;

	for original in [false, true] {
		let reply = not_found(target.as_str(), original).await?;

		assert_eq!(reply, unknown, "asking for the original: {original}");
	}

	Ok(())
}

/// A moderator is told that an original no longer stored was deleted (MSC2815).
///
/// The redacted event is still served without the flag, and a member below the
/// redact level is refused as while the original was stored.
#[tracing::instrument(level = "debug", skip_all)]
async fn lost_original_is_answered_as_deleted(
	author: &Client<'_>,
	member: &Client<'_>,
	room: &RoomId,
	target: &EventId,
) -> Result {
	let target_id = target.as_str();

	event_refused(author, room, target_id, true, StatusCode::NOT_FOUND, CONTENT_DELETED).await?;

	let event = author.event(room, target).await?;

	assert_eq!(event["content"], json!({}), "not the redacted event: {event}");

	event_refused(member, room, target_id, true, StatusCode::FORBIDDEN, "M_FORBIDDEN")
		.map_ok(drop)
		.await
}

/// A stored original that cannot be read is a server error, not a deletion.
///
/// The row is overwritten with text that is not JSON. The original may still be
/// recovered from a damaged row, so the client must not be told it is gone.
#[tracing::instrument(level = "debug", skip_all)]
async fn unreadable_original_is_a_server_error(
	author: &Client<'_>,
	room: &RoomId,
	target: &EventId,
) -> Result {
	author.services.db["eventid_originalpdu"].insert(target, b"not JSON");

	let status = StatusCode::INTERNAL_SERVER_ERROR;

	event_refused(author, room, target.as_str(), true, status, "M_UNKNOWN")
		.map_ok(drop)
		.await
}

/// A moderator who ignores a sender is refused the original of their sticky
/// event.
///
/// Only the sticky field brings a custom type under the ignore list (MSC4480),
/// and redaction drops it, so the redacted event is still served.
#[tracing::instrument(level = "debug", skip_all)]
async fn ignored_sticky_original_is_refused(
	moderator: &Client<'_>,
	moderator_id: &UserId,
	sender: &Client<'_>,
	sender_id: &UserId,
	room: &RoomId,
) -> Result {
	let send = format!("rooms/{room}/send/org.example.custom/sticky-txn?{STICKY_MS}=60000");
	let sticky = sender.put_event(&send, &json!({})).await?;
	let ignore_path = format!("user/{moderator_id}/account_data/m.ignored_user_list");
	let ignored_users = json!({"ignored_users": {sender_id.as_str(): {}}});

	moderator
		.redact(room, &sticky, "sticky-redaction")
		.await?;

	moderator
		.put(&ignore_path, &ignored_users)
		.await?;

	moderator.event(room, &sticky).await?;

	let status = StatusCode::NOT_FOUND;
	let errcode = "UK.TIMEDOUT.MSC4406.SENDER_IGNORED";

	event_refused(moderator, room, sticky.as_str(), true, status, errcode)
		.map_ok(drop)
		.await
}

/// Asserts that a request for an event, or for its retained original, is
/// refused with this status and errcode, and returns the refusal.
#[tracing::instrument(level = "debug", skip_all)]
async fn event_refused(
	client: &Client<'_>,
	room: &RoomId,
	event: &str,
	original: bool,
	status: StatusCode,
	errcode: &str,
) -> Result<Value> {
	let path = format!("rooms/{room}/event/{event}?{UNREDACTED}={original}");
	let response = client.get_url(&client.url(&path)).await?;

	refused(response, status, errcode).await
}

fn assert_unmarked(reply: &Value) {
	assert!(!reply.to_string().contains(SENDER_DEVICE), "{reply}");
}

fn assert_aged(served: &Value) {
	assert!(served["unsigned"]["age"].is_i64(), "served without its age: {served}");
}

/// Asserts the reply serves this event, no transaction ID and no device marker.
///
/// The whole reply is scanned, so the events served around this one count too.
fn assert_stripped(reply: &Value, served: &Value, event_id: &EventId) {
	assert_eq!(served["event_id"], event_id.as_str(), "{reply}");
	assert!(!reply.to_string().contains("transaction_id"), "{reply}");
	assert_unmarked(reply);
}

/// The client's initial sync.
///
/// Its timeline is long enough to hold every event the test sends.
#[tracing::instrument(level = "debug", skip_all)]
async fn synced(client: &Client<'_>, user_id: &UserId) -> Result<Value> {
	let filter = json!({ "room": { "timeline": { "limit": 50 } } });
	let created = client
		.post(&format!("user/{user_id}/filter"), &filter)
		.await?;

	client
		.get(&format!("sync?timeout=0&filter={}", field(&created, "filter_id")?))
		.await
}

/// Push rules see neither the device marker nor the other private fields.
///
/// The member's rule on the marker would highlight the author's next message if
/// push conditions saw it; the same rule on a dotted content key, which they do
/// see, highlights the control.
#[tracing::instrument(level = "debug", skip_all)]
async fn push_rules_see_no_marker(
	author: &Client<'_>,
	member: &Client<'_>,
	room: &RoomId,
) -> Result {
	let rule = |key: &str| {
		json!({
			"conditions": [{ "kind": "event_match", "key": key, "pattern": "*" }],
			"actions": ["notify", { "set_tweak": "highlight" }],
		})
	};

	let marker = rule(r"unsigned.org\.tuwunel\.device_id");
	let control_rule = rule(r"content.org\.example\.probe");

	member
		.put("pushrules/global/override/marker", &marker)
		.await?;

	member
		.put("pushrules/global/override/control", &control_rule)
		.await?;

	let message = author
		.send_text(room, "probe-txn", "probe")
		.await?;

	let content = json!({ "msgtype": "m.text", "body": "control", "org.example.probe": "on" });
	let control = author
		.put_event(&format!("rooms/{room}/send/m.room.message/control-txn"), &content)
		.await?;

	let reply = member.get("notifications").await?;

	assert_eq!(
		highlights(&reply, &control),
		Some(true),
		"the control did not highlight: {reply}"
	);

	assert_eq!(highlights(&reply, &message), Some(false), "a push rule saw the marker: {reply}");

	Ok(())
}

/// Whether the notification of `event_id` highlights.
///
/// `None` when the reply holds no notification of it, so a missing push never
/// reads as a quiet one.
fn highlights(reply: &Value, event_id: &EventId) -> Option<bool> {
	let notification = reply["notifications"]
		.as_array()?
		.iter()
		.find(|notification| notification["event"]["event_id"] == event_id.as_str())?;

	let highlight =
		|action: &Value| action["set_tweak"] == "highlight" && action["value"] != false;

	notification["actions"]
		.as_array()
		.map(|actions| actions.iter().any(highlight))
}

/// A send's retry returns the event ID recorded for its transaction.
///
/// A send stored with an error, a reaction now a duplicate of itself, and a
/// response recorded under the unscoped key each answer a retry with the event
/// first stored, and append nothing.
async fn sends(services: &Services, base: &str) -> Result {
	let author = register(services, "author", TOKEN).await?;
	let (_, device, _) = services.users.find_from_token(TOKEN).await?;
	let client = Client { services, base, token: TOKEN };
	let room = client.create_room(&json!({})).await?;
	let txn = |txn_id: &'static str| RoomTxn {
		user_id: &author,
		device_id: Some(&device),
		txn_id: txn_id.into(),
		room_id: &room,
	};

	damage_root(services, &room).await?;

	// An unreadable thread root passes the send's checks and fails the thread
	// effect after the event is stored.
	let orphan = json!({
		"msgtype": "m.text",
		"body": "orphan",
		"m.relates_to": {"rel_type": "m.thread", "event_id": DAMAGED_ROOT},
	});

	let path = format!("rooms/{room}/send/m.room.message/orphan");
	let response = client
		.request(Method::PUT, &client.url(&path), &orphan)
		.await?;

	let stored = latest(services, &room).await?;
	let event = client.event(&room, &stored).await?;
	let error = refused(response, StatusCode::BAD_REQUEST, "M_INVALID_PARAM").await?;

	assert_eq!(error["error"], THREAD_ERROR, "not the thread error: {error}");
	assert_eq!(event["content"]["body"], "orphan", "the send was not stored: {event}");

	let retry = client.put_event(&path, &orphan).await?;
	let recorded = services
		.transaction_ids
		.existing_room_txnid(txn("orphan"), RoomScope::Send("m.room.message"))
		.await?;

	assert_eq!(retry, stored, "the retry answered another event");
	assert_eq!(&*recorded, stored.as_bytes(), "the transaction records another event");
	assert_eq!(latest(services, &room).await?, stored, "the retry appended an event");

	let target = client
		.send_text(&room, "target", "target")
		.await?;

	let reaction = json!({
		"m.relates_to": {"rel_type": "m.annotation", "event_id": target, "key": "+1"},
	});

	let react = |txn_id| format!("rooms/{room}/send/m.reaction/{txn_id}");
	let reacted = client
		.put_event(&react("react"), &reaction)
		.await?;

	let again = client
		.put_event(&react("react"), &reaction)
		.await?;

	let response = client
		.request(Method::PUT, &client.url(&react("react-again")), &reaction)
		.await?;

	assert_eq!(again, reacted, "the reaction's retry was refused or resent");
	refused(response, StatusCode::BAD_REQUEST, "M_DUPLICATE_ANNOTATION").await?;
	assert_eq!(latest(services, &room).await?, reacted, "a refused reaction appended");

	let message = client
		.send_text(&room, "message", "message")
		.await?;

	for txn_id in ["legacy", "mismatch"] {
		let txn_id: &TransactionId = txn_id.into();
		let transaction = ClientTxn::Legacy {
			user_id: &author,
			device_id: Some(&device),
			txn_id,
		};

		record_client_txn(services, transaction, &message);
	}

	let legacy = client
		.send_text(&room, "legacy", "legacy")
		.await?;

	let migrated = services
		.transaction_ids
		.existing_room_txnid(txn("legacy"), RoomScope::Send("m.room.message"))
		.await?;

	assert_eq!(legacy, message, "the unscoped response was not answered");
	assert_eq!(&*migrated, message.as_bytes(), "nor moved to the scoped key");
	assert_eq!(latest(services, &room).await?, message, "the legacy hit appended");

	let other_type = format!("rooms/{room}/send/org.example.other/mismatch");
	let sent = client
		.put_event(&other_type, &json!({"body": "other"}))
		.await?;

	assert_ne!(sent, message, "an unscoped response for another type was answered");
	assert_eq!(latest(services, &room).await?, sent, "the mismatched send appended nothing");

	// A retry is recognised before the sender's policy, which has changed since.
	services.users.set_suspended(&author, &author);

	let retry = client
		.send_text(&room, "message", "message")
		.await?;

	let path = format!("rooms/{room}/send/m.room.message/refused");
	let new = json!({"msgtype": "m.text", "body": "new"});

	assert_eq!(retry, message, "the retry was judged as a new message");

	forbidden(&client, &path, &new, "M_USER_SUSPENDED").await
}

/// Asserts that a PUT is refused with 403 and this errcode.
#[tracing::instrument(level = "debug", skip_all)]
async fn forbidden(client: &Client<'_>, path: &str, body: &Value, errcode: &str) -> Result {
	let response = client
		.request(Method::PUT, &client.url(path), body)
		.await?;

	refused(response, StatusCode::FORBIDDEN, errcode)
		.map_ok(|_| ())
		.await
}
