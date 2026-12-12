#![cfg(test)]

use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use tuwunel_core::{
	Result,
	ruma::{EventId, RoomId, TransactionId, UserId},
};
use tuwunel_service::{
	Services,
	transaction_ids::{RoomScope, RoomTxn},
	users::NewDevice,
};

use self::{
	client::{Client, field, register},
	fixture::boot,
	latest::latest,
	obligations::drained,
};

mod client;
mod fixture;

#[path = "client/event.rs"]
mod event;

#[path = "client/get.rs"]
mod get;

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

/// The unsigned key recording the sending device.
///
/// No reply may carry it, not even one to the device it names.
const SENDER_DEVICE: &str = "org.tuwunel.device_id";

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

	Ok(())
}

async fn readers(services: &Services, base: &str) -> Result {
	let author_id = register(services, "author", TOKEN).await?;

	register(services, "member", MEMBER_TOKEN).await?;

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

	assert_eq!(hit(&reply)["unsigned"]["transaction_id"], "message-txn", "{reply}");
	assert_unmarked(&reply);

	for reader in [&second, &member] {
		let reply = reader.post("search", &search).await?;

		assert_stripped(&reply, &hit(&reply), &message);
	}

	let reply = member.get("notifications").await?;

	assert_stripped(&reply, &reply["notifications"][0]["event"], &message);

	let reply = synced(&author, &author_id).await?;

	assert!(reply.to_string().contains("message-txn"), "{reply}");
	assert_unmarked(&reply);

	let reply = synced(&second, &author_id).await?;
	let text = reply.to_string();

	assert!(text.contains(message.as_str()), "{reply}");
	assert!(!text.contains("transaction_id"), "{reply}");
	assert_unmarked(&reply);

	push_rules_see_no_marker(&author, &member, &room).await
}

fn assert_unmarked(reply: &Value) {
	assert!(!reply.to_string().contains(SENDER_DEVICE), "{reply}");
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

	// An unknown thread root passes the send's checks and fails the thread
	// effect after the event is stored.
	let orphan = json!({
		"msgtype": "m.text",
		"body": "orphan",
		"m.relates_to": {"rel_type": "m.thread", "event_id": "$unknown:localhost"},
	});

	let path = format!("rooms/{room}/send/m.room.message/orphan");
	let response = client
		.request(Method::PUT, &client.url(&path), &orphan)
		.await?;

	let status = response.status();
	let error: Value = response.json().await?;
	let stored = latest(services, &room).await?;
	let event = client.event(&room, &stored).await?;
	let thread_error = error["error"]
		.as_str()
		.is_some_and(|text| text.contains("thread message"));

	assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
	assert_eq!(error["errcode"], "M_INVALID_PARAM", "not the thread error: {error}");
	assert!(thread_error, "not the thread error: {error}");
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

	let status = response.status();
	let error: Value = response.json().await?;

	assert_eq!(again, reacted, "the reaction's retry was refused or resent");
	assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
	assert_eq!(error["errcode"], "M_DUPLICATE_ANNOTATION", "{error}");
	assert_eq!(latest(services, &room).await?, reacted, "a refused reaction appended");

	let message = client
		.send_text(&room, "message", "message")
		.await?;

	for txn_id in ["legacy", "mismatch"] {
		let txn_id: &TransactionId = txn_id.into();

		services
			.transaction_ids
			.add_txnid(&author, Some(&device), txn_id, message.as_bytes());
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

	Ok(())
}
