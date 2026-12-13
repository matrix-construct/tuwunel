//! Tests Web Push delivery of notifications and badges against a TLS push
//! service.
//!
//! One boot runs every case in turn in one room, where bob writes to alice.
//! Each case registers its own subscription and removes it at the end, so a
//! message reaches only the pusher under test.

use std::time::{Duration, Instant};

use axum::http::{HeaderName, HeaderValue, StatusCode, header::RETRY_AFTER};
use serde_json::{Value, from_slice, json, to_vec};
use tuwunel_core::{
	Result,
	ruma::{OwnedEventId, OwnedRoomId, OwnedUserId},
	utils::webpush::Receiver,
};
use tuwunel_service::Services;

use super::{
	client::{Client, field, poll_until, register},
	fixture::boot,
	harness::{
		APP_ID, ENDPOINT, Harness, activate, activated, activation, header, pusher, row, set,
		with,
	},
	membership::room_path,
	push_service::{Captured, PushService},
	queue::handed_off,
};

const ALICE_TOKEN: &str = "webpush-deliver-alice-token-00001";

const BOB_TOKEN: &str = "webpush-deliver-bob-token-0000001";

/// How long a queued message may take to be sent and answered.
///
/// It covers the retry case's throttled attempts with room to spare.
const SETTLED: Duration = Duration::from_secs(20);

struct Chat {
	room_id: OwnedRoomId,
	bob_id: OwnedUserId,
}

/// A notification bob's message made, as alice's push service received it.
///
/// The body is the push's plaintext, opened with the subscription's keys.
struct Notified {
	subscription: Receiver,
	push: Captured,
	body: Value,
	event_id: OwnedEventId,
}

/// A notification goes to an activated Web Push pusher, flat and sealed, and
/// the push service's answer decides what becomes of it.
///
/// Nothing goes to a pusher its client has not activated.
pub(super) fn delivery() -> Result {
	let options = [
		"logging.enable=false",
		"network.http.allow_invalid_tls_certificates=true",
		"network.http.ip_range_denylist=[]",
		"sending.timeout=1",
		"sending.retry_backoff_limit=5",
	];

	boot("webpush-deliver", options, exercise)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	let alice_id = register(services, "webpushdeliveralice", ALICE_TOKEN).await?;
	let bob_id = register(services, "webpushdeliverbob", BOB_TOKEN).await?;
	let push = PushService::start(services).await?;
	let h = &mut Harness {
		services,
		alice: Client { services, base, token: ALICE_TOKEN },
		alice_id,
		bob: Client { services, base, token: BOB_TOKEN },
		push,
	};

	let room_id = h
		.alice
		.create_room(&json!({ "preset": "private_chat" }))
		.await?;

	h.alice.admit(&room_id, &h.bob, &bob_id).await?;

	let chat = &Chat { room_id, bob_id };

	nothing_before_ack(h, chat).await?;
	unacknowledged_rows_stay_silent(h, chat).await?;
	message_after_ack(h, chat).await?;
	event_id_only(h, chat).await?;
	badge(h, chat).await?;
	retry_after(h, chat).await?;
	refused_drops(h, chat).await?;
	gone_deletes(h, chat).await
}

/// A pusher awaiting activation is sent nothing for a message, and the message
/// leaves the queue.
///
/// MSC4174 sends no notification before the client proves the subscription.
#[tracing::instrument(level = "debug", skip_all)]
async fn nothing_before_ack(h: &mut Harness<'_>, chat: &Chat) -> Result {
	let (subscription, _) = pending(h, None).await?;

	silent(h, chat, "before-the-acknowledgement").await?;

	remove(h, &subscription).await
}

/// A row carrying no acknowledgement is sent nothing, whether it came from
/// another server or stores `activated` itself.
///
/// Only the acknowledgement this server records activates a pusher.
#[tracing::instrument(level = "debug", skip_all)]
async fn unacknowledged_rows_stay_silent(h: &mut Harness<'_>, chat: &Chat) -> Result {
	let (subscription, _) = pending(h, None).await?;
	let pushkey = subscription.pushkey();
	let migrated = without_activation(row(h, &pushkey).await?);
	let claimed = with(migrated.clone(), "activated", json!(true));

	for (stored, what) in [(migrated, "a-migrated-row"), (claimed, "a-row-claiming-activation")] {
		h.services.db["senderkey_pusher"]
			.put_raw((&h.alice_id, pushkey.as_str()), to_vec(&stored)?);

		silent(h, chat, what).await?;
	}

	remove(h, &subscription).await
}

/// An activated pusher receives the notification flat and sealed, with the
/// counts at the top and nested, its `default_payload`, and its device with
/// the tweaks its rules set.
///
/// It is kept two days for an offline device, and a direct message is urgent.
#[tracing::instrument(level = "debug", skip_all)]
async fn message_after_ack(h: &mut Harness<'_>, chat: &Chat) -> Result {
	let Notified { subscription, push, body, event_id } =
		notified(h, chat, None, "after-ack").await?;

	assert_eq!(push.target(), ENDPOINT);
	assert_eq!(header(&push, &HeaderName::from_static("ttl")), "172800");
	assert_eq!(body["event_id"], event_id.as_str());
	assert_eq!(body["type"], "m.room.message");
	assert_eq!(body["sender"], chat.bob_id.as_str());
	assert_eq!(body["content"]["body"], "after-ack");
	assert_eq!(body["user_id"], h.alice_id.as_str(), "the default_payload");
	assert!(body["unread"].as_u64().gt(&Some(0)), "{body}");
	assert_eq!(body["counts"]["unread"], body["unread"]);

	let devices = json!([{
		"app_id": APP_ID,
		"pushkey": subscription.pushkey(),
		"tweaks": { "sound": "default" },
	}]);

	assert_eq!(body["devices"], devices, "the direct message rule's sound");

	remove(h, &subscription).await
}

/// An `event_id_only` pusher receives the IDs, the counts and its device but no
/// `type`, so its client fetches the event.
///
/// Its notice is as urgent as the full one.
#[tracing::instrument(level = "debug", skip_all)]
async fn event_id_only(h: &mut Harness<'_>, chat: &Chat) -> Result {
	let Notified { subscription, body, event_id, .. } =
		notified(h, chat, Some("event_id_only"), "event-id-only").await?;

	assert_eq!(body["event_id"], event_id.as_str());
	assert!(body["unread"].is_u64(), "{body}");
	assert!(body["counts"]["unread"].is_u64(), "{body}");
	assert!(body.get("type").is_none(), "{body}");
	assert!(body.get("content").is_none(), "{body}");
	assert_eq!(body["devices"], identity(&subscription), "no tweaks");

	remove(h, &subscription).await
}

fn identity(subscription: &Receiver) -> Value {
	json!([{ "app_id": APP_ID, "pushkey": subscription.pushkey() }])
}

/// Reading the room after a delivered message sends one badge update at normal
/// urgency.
///
/// The delivered message recorded a nonzero count, so the cleared count goes.
/// Recording it holds back the next refresh at the same count.
#[tracing::instrument(level = "debug", skip_all)]
async fn badge(h: &mut Harness<'_>, chat: &Chat) -> Result {
	let Notified { subscription, event_id, .. } = notified(h, chat, None, "badge").await?;
	let markers = json!({ "m.read": event_id });

	h.alice
		.post(&room_path(&chat.room_id, "read_markers"), &markers)
		.await?;

	let push = h.push.next().await?;
	let body = decrypted(&subscription, &push)?;

	assert_eq!(header(&push, &HeaderName::from_static("urgency")), "normal");
	assert_eq!(body["unread"], 0);
	assert_eq!(body["counts"], json!({ "unread": 0 }));
	assert_eq!(body["user_id"], h.alice_id.as_str(), "the default_payload");
	assert_eq!(body["devices"], identity(&subscription));
	assert!(body.get("event_id").is_none(), "{body}");

	h.services
		.sending
		.refresh_push_badge(&h.alice_id)
		.await?;

	let after = say(h, chat, "after-badge").await?;
	let push = h.push.next().await?;
	let body = decrypted(&subscription, &push)?;

	assert_eq!(body["event_id"], after.as_str(), "the unchanged count went again");

	remove(h, &subscription).await
}

/// A 429 holds the retry back for its `Retry-After`, past the shorter curve.
///
/// A retry wake is jittered by up to another delay-width, at least three
/// seconds: the one-second curve alone retries within three seconds, and a
/// four-second hold within seven. The push service throttles twice, then takes
/// the third attempt.
#[tracing::instrument(level = "debug", skip_all)]
async fn retry_after(h: &mut Harness<'_>, chat: &Chat) -> Result {
	let subscription = subscribed(h, None).await?;

	h.push
		.reply(StatusCode::TOO_MANY_REQUESTS, [(RETRY_AFTER, HeaderValue::from_static("4"))]);

	let event_id = say(h, chat, "retry-after").await?;

	h.push.next().await?;

	let throttled = Instant::now();

	h.push.next().await?;

	let held = throttled.elapsed();

	h.push.reply(StatusCode::CREATED, []);
	h.push.next().await?;
	handed_off(h.services, &event_id, SETTLED).await?;

	assert!(held >= Duration::from_millis(3500), "retried after {held:?}");
	assert!(held <= Duration::from_millis(7500), "retried after {held:?}");

	remove(h, &subscription).await
}

/// A message the push service refuses is dropped, not retried, and the pusher
/// stays.
///
/// The refusal concerns the message, not the subscription.
#[tracing::instrument(level = "debug", skip_all)]
async fn refused_drops(h: &mut Harness<'_>, chat: &Chat) -> Result {
	let subscription = answered(h, chat, StatusCode::BAD_REQUEST, "refused").await?;

	assert!(h.push.none_yet(), "a refused message was retried");
	assert_eq!(activated(&h.alice, &subscription.pushkey()).await?, Some(json!(true)));

	remove(h, &subscription).await
}

/// A subscription the push service reports gone has its pusher deleted.
///
/// The client registers again to get notifications back.
#[tracing::instrument(level = "debug", skip_all)]
async fn gone_deletes(h: &mut Harness<'_>, chat: &Chat) -> Result {
	let subscription = answered(h, chat, StatusCode::GONE, "gone").await?;
	let pushkey = subscription.pushkey();
	let deleted = async || {
		activated(&h.alice, &pushkey)
			.await
			.is_ok_and(|listed| listed.is_none())
	};

	assert!(poll_until(SETTLED, deleted).await, "the pusher outlived its subscription");

	Ok(())
}

/// Sends bob's message and checks nothing reaches the push service once it has
/// left the queue.
///
/// The queue drains only once the message was handled, so the silence is not a
/// race.
#[tracing::instrument(level = "debug", skip_all)]
async fn silent(h: &mut Harness<'_>, chat: &Chat, what: &str) -> Result {
	let event_id = say(h, chat, what).await?;

	handed_off(h.services, &event_id, SETTLED).await?;

	assert!(h.push.none_yet(), "{what} was pushed a notification");

	Ok(())
}

/// Registers a new subscription as alice and takes its activation push,
/// returning the subscription and its token.
///
/// The data carries a `default_payload` naming alice, which every push carries.
#[tracing::instrument(level = "debug", skip_all)]
async fn pending(h: &mut Harness<'_>, format: Option<&str>) -> Result<(Receiver, String)> {
	let subscription = Receiver::generate()?;
	let url = h.push.url(ENDPOINT);
	let data = json!({
		"url": url,
		"auth": subscription.auth(),
		"format": format,
		"default_payload": { "user_id": h.alice_id },
	});

	let body = pusher("webpush", &subscription.pushkey(), &data);

	assert_eq!(set(&h.alice, &body).await?, (StatusCode::CREATED, None));

	let token = activation(h, &subscription, ENDPOINT).await?;

	Ok((subscription, token))
}

#[tracing::instrument(level = "debug", skip_all)]
async fn subscribed(h: &mut Harness<'_>, format: Option<&str>) -> Result<Receiver> {
	let (subscription, token) = pending(h, format).await?;

	activate(h, &subscription.pushkey(), &token).await?;

	Ok(subscription)
}

/// Activates a new subscription, sends bob's message, and opens the notification
/// it makes.
///
/// A direct message is urgent in either format.
#[tracing::instrument(level = "debug", skip_all)]
async fn notified(
	h: &mut Harness<'_>,
	chat: &Chat,
	format: Option<&str>,
	text: &str,
) -> Result<Notified> {
	let subscription = subscribed(h, format).await?;
	let event_id = say(h, chat, text).await?;
	let push = h.push.next().await?;
	let body = decrypted(&subscription, &push)?;

	assert_eq!(header(&push, &HeaderName::from_static("urgency")), "high");
	assert_eq!(body["room_id"], chat.room_id.as_str());

	Ok(Notified { subscription, push, body, event_id })
}

/// Activates a new subscription and has the push service answer bob's message
/// with `status`, once.
///
/// The message has left the queue when this returns, and later pushes are
/// accepted again.
#[tracing::instrument(level = "debug", skip_all)]
async fn answered(
	h: &mut Harness<'_>,
	chat: &Chat,
	status: StatusCode,
	text: &str,
) -> Result<Receiver> {
	let subscription = subscribed(h, None).await?;

	h.push.reply(status, []);

	let event_id = say(h, chat, text).await?;

	h.push.next().await?;
	handed_off(h.services, &event_id, SETTLED).await?;
	h.push.reply(StatusCode::CREATED, []);

	Ok(subscription)
}

/// Sends a text message from bob into the room.
///
/// The text doubles as the transaction ID, so each message needs distinct
/// text.
#[tracing::instrument(level = "debug", skip_all)]
async fn say(h: &Harness<'_>, chat: &Chat, text: &str) -> Result<OwnedEventId> {
	let path = room_path(&chat.room_id, &format!("send/m.room.message/{text}"));
	let content = json!({ "msgtype": "m.text", "body": text });
	let sent = h.bob.put(&path, &content).await?;
	let event_id = field(&sent, "event_id")?.try_into()?;

	Ok(event_id)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn remove(h: &Harness<'_>, subscription: &Receiver) -> Result {
	let delete = json!({ "kind": null, "app_id": APP_ID, "pushkey": subscription.pushkey() });

	assert_eq!(set(&h.alice, &delete).await?, (StatusCode::OK, None));

	Ok(())
}

fn decrypted(subscription: &Receiver, push: &Captured) -> Result<Value> {
	Ok(from_slice(&subscription.decrypt(&push.body)?)?)
}

/// The row without the keys that record its Web Push activation, as another
/// server would have stored it.
///
/// Every such key is prefixed `webpush_`.
fn without_activation(row: Value) -> Value {
	let Value::Object(fields) = row else {
		return row;
	};

	fields
		.into_iter()
		.filter(|(key, _)| !key.starts_with("webpush_"))
		.collect()
}
