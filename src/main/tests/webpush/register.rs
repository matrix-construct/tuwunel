//! Tests Web Push registration through `/pushers/set` against a TLS push
//! service.
//!
//! One boot runs every case in turn, each taking the pushes it caused.

use axum::http::{
	HeaderName, HeaderValue, Method, StatusCode,
	header::{AUTHORIZATION, CONTENT_ENCODING, CONTENT_TYPE, LOCATION},
};
use serde_json::{Map, Value, from_slice, json, to_vec};
use tuwunel_core::{
	Result, err,
	ruma::OwnedUserId,
	utils::{time::now_millis, webpush::Receiver},
};
use tuwunel_service::Services;

use super::{
	client::{Client, register},
	fixture::boot,
	push_service::{Captured, PushService},
};

const ALICE_TOKEN: &str = "webpush-register-alice-token-00001";

const BOB_TOKEN: &str = "webpush-register-bob-token-0000001";

const APP_ID: &str = "org.example.web";

const ENDPOINT: &str = "/up1?up=1";

// The endpoint a moved subscription sends to.
const MOVED: &str = "/up2?up=1";

// A 64-byte pushkey, one byte short of a P-256 point.
const SHORT_PUSHKEY: &str = concat!(
	"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
	"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
);

// An uncompressed point of the right length, `(0, 0)`, which is not on P-256.
const OFF_CURVE_PUSHKEY: &str = concat!(
	"BAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
	"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
);

// A 15-byte secret, one byte short.
const SHORT_AUTH: &str = "AAAAAAAAAAAAAAAAAAAA";

struct Harness<'a> {
	services: &'a Services,
	alice: Client<'a>,
	alice_id: OwnedUserId,
	bob: Client<'a>,
	push: PushService,
}

/// A Web Push registration answers 201 after pushing an activation token to
/// the subscription, and a refused one stores nothing and pushes nothing.
///
/// The token stays in the pusher's row until acknowledged. A pusher
/// acknowledged for the same URL and secret answers 200. A push service
/// answering that the subscription is gone fails the registration.
#[test]
fn registration() -> Result {
	let options = [
		"logging.enable=false",
		"network.http.allow_invalid_tls_certificates=true",
		"network.http.ip_range_denylist=[]",
	];

	boot("webpush-register", options, exercise)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	let alice_id = register(services, "webpushalice", ALICE_TOKEN).await?;

	register(services, "webpushbob", BOB_TOKEN).await?;

	let push = PushService::start(services).await?;
	let h = &mut Harness {
		services,
		alice: Client { services, base, token: ALICE_TOKEN },
		alice_id,
		bob: Client { services, base, token: BOB_TOKEN },
		push,
	};

	let subscription = Receiver::generate()?;

	activation_push(h, &subscription).await?;
	unacknowledged_reposts_201(h, &subscription).await?;
	acknowledged_binding_reposts_200(h, &subscription).await?;
	moved_binding_needs_activation(h, &subscription).await?;
	changed_app_needs_activation(h).await?;
	kinds_listed_by_name(h, &subscription).await?;
	refusals(h, &subscription).await?;
	gone_subscription_fails(h).await?;
	stalled_gone_still_fails(h).await?;
	redirect_not_followed(h).await?;
	no_content_type(h).await?;
	gone_replacement_keeps_the_other_account(h).await?;
	acknowledged_repost_evicts_after_append(h).await?;
	spellings_evict_each_other(h).await
}

/// The registration answers 201 once the activation push went out, and the
/// row keeps its token but no `activated` the client sent.
///
/// Only the server records activation, so a client claiming it is ignored.
#[tracing::instrument(level = "debug", skip_all)]
async fn activation_push(h: &mut Harness<'_>, subscription: &Receiver) -> Result {
	let pushkey = subscription.pushkey();
	let url = h.push.url(ENDPOINT);
	let body = with(web_push("webpush", subscription, &url), "activated", json!(true));
	let issued = now_millis();
	let status = set(&h.alice, &body).await?;
	let answered = now_millis();
	let token = activation(h, subscription, ENDPOINT).await?;
	let row = row(h, &pushkey).await?;
	let listed = h.alice.get("pushers").await?;
	let lifetime = 5 * 60 * 1000;
	let window = issued.saturating_add(lifetime)..=answered.saturating_add(lifetime);
	let expires = row["webpush_token_expires"].as_u64();

	assert_eq!(status, (StatusCode::CREATED, None));
	assert_eq!(row["webpush_token"], token, "the row keeps the token");
	assert!(expires.is_some_and(|expires| window.contains(&expires)), "{row}");
	assert!(row.get("webpush_acked").is_none(), "the row is not acknowledged: {row}");
	assert!(row.get("activated").is_none(), "the row has no activated: {row}");
	assert!(listed["pushers"][0].get("activated").is_none(), "listed: {listed}");

	Ok(())
}

fn with(mut body: Value, key: &str, value: Value) -> Value {
	body[key] = value;
	body
}

/// Posting an unacknowledged pusher again pushes a new token.
///
/// A client that missed the first push recovers by registering again.
#[tracing::instrument(level = "debug", skip_all)]
async fn unacknowledged_reposts_201(h: &mut Harness<'_>, subscription: &Receiver) -> Result {
	let earlier = row(h, &subscription.pushkey()).await?;
	let url = h.push.url(ENDPOINT);
	let status = set(&h.alice, &web_push("webpush", subscription, &url)).await?;
	let token = activation(h, subscription, ENDPOINT).await?;

	assert_eq!(status, (StatusCode::CREATED, None));
	assert_ne!(earlier["webpush_token"], token, "a new token is pushed");

	Ok(())
}

/// A pusher acknowledged for the same URL and secret answers 200 and pushes
/// nothing, whatever else changed.
///
/// Only the URL and secret say where pushes go, so only they need proving.
#[tracing::instrument(level = "debug", skip_all)]
async fn acknowledged_binding_reposts_200(
	h: &mut Harness<'_>,
	subscription: &Receiver,
) -> Result {
	let pushkey = subscription.pushkey();
	let url = h.push.url(ENDPOINT);
	let data = json!({
		"url": url,
		"auth": subscription.auth(),
		"default_payload": { "user_id": h.alice_id },
	});

	acknowledge(h, &pushkey).await?;

	let body = with(pusher("webpush", &pushkey, &data), "activated", json!("false"));
	let status = set(&h.alice, &body).await?;
	let row = row(h, &pushkey).await?;
	let listed = listed_pusher(&h.alice, &pushkey).await?;

	assert_eq!(status, (StatusCode::OK, None));
	assert!(listed.is_some_and(|pusher| pusher.get("activated").is_none()));
	assert!(h.push.none_yet(), "an acknowledged pusher was pushed a token");
	assert_eq!(row["webpush_acked"], true, "the acknowledgement is kept: {row}");
	assert!(row.get("webpush_token").is_none(), "no token is issued: {row}");

	Ok(())
}

/// An acknowledged pusher posted with another URL, or another secret, awaits
/// activation again.
///
/// The acknowledgement proved the old subscription, not the new one.
#[tracing::instrument(level = "debug", skip_all)]
async fn moved_binding_needs_activation(h: &mut Harness<'_>, subscription: &Receiver) -> Result {
	let pushkey = subscription.pushkey();
	let moved = h.push.url(MOVED);

	acknowledge(h, &pushkey).await?;

	let status = set(&h.alice, &web_push("webpush", subscription, &moved)).await?;

	assert_eq!(status, (StatusCode::CREATED, None), "a moved URL is activated again");

	activation(h, subscription, MOVED).await?;
	acknowledge(h, &pushkey).await?;

	let data = json!({ "url": moved, "auth": Receiver::generate()?.auth() });
	let status = set(&h.alice, &pusher("webpush", &pushkey, &data)).await?;

	assert_eq!(status, (StatusCode::CREATED, None), "a new secret is activated again");
	assert_eq!(h.push.next().await?.target(), MOVED, "the activation push went out");

	Ok(())
}

/// A replacement app must acknowledge its own challenge.
///
/// Deleting the original app's pusher leaves the replacement in place.
#[tracing::instrument(level = "debug", skip_all)]
async fn changed_app_needs_activation(h: &mut Harness<'_>) -> Result {
	let subscription = Receiver::generate()?;
	let pushkey = subscription.pushkey();
	let body = web_push("webpush", &subscription, &h.push.url(ENDPOINT));

	assert_eq!(set(&h.alice, &body).await?, (StatusCode::CREATED, None));

	let token = activation(h, &subscription, ENDPOINT).await?;

	acknowledge(h, &pushkey).await?;

	let app = "org.example.other";
	let replacement = with(body, "app_id", json!(app));

	assert_eq!(set(&h.alice, &replacement).await?, (StatusCode::CREATED, None));

	let push = h.push.next().await?;
	let challenge: Value = from_slice(&subscription.decrypt(&push.body)?)?;
	let fresh = challenge["ack_token"]
		.as_str()
		.unwrap_or_default();

	assert_eq!(challenge["app_id"], app);
	assert!(!fresh.is_empty());
	assert_ne!(fresh, token);

	let delete = json!({ "app_id": APP_ID, "pushkey": pushkey, "kind": null });

	assert_eq!(set(&h.alice, &delete).await?, (StatusCode::OK, None));

	let listed = listed_pusher(&h.alice, &pushkey).await?;

	assert!(listed.is_some_and(|pusher| pusher["app_id"] == app));

	Ok(())
}

/// Each Web Push kind is listed under the name it was registered with.
///
/// A client registering the unstable name looks for it in the listing.
#[tracing::instrument(level = "debug", skip_all)]
async fn kinds_listed_by_name(h: &mut Harness<'_>, subscription: &Receiver) -> Result {
	let unstable = Receiver::generate()?;
	let url = h.push.url(ENDPOINT);
	let kind = "org.matrix.msc4174.webpush";
	let status = set(&h.alice, &web_push(kind, &unstable, &url)).await?;

	assert_eq!(status, (StatusCode::CREATED, None));

	activation(h, &unstable, ENDPOINT).await?;

	let listed = h.alice.get("pushers").await?;
	let kind_of = |pushkey: &str| {
		listed["pushers"]
			.as_array()
			.into_iter()
			.flatten()
			.find(|pusher| pusher["pushkey"] == pushkey)
			.map(|pusher| pusher["kind"].clone())
	};

	assert_eq!(kind_of(&subscription.pushkey()), Some(json!("webpush")), "{listed}");
	assert_eq!(kind_of(&unstable.pushkey()), Some(json!(kind)), "{listed}");

	Ok(())
}

/// Each invalid registration answers 400 `M_INVALID_PARAM`, stores nothing and
/// pushes nothing, and a refused one evicts no other user's pusher.
///
/// A `default_payload` of 1024 bytes serialized is the largest accepted.
#[tracing::instrument(level = "debug", skip_all)]
async fn refusals(h: &mut Harness<'_>, subscription: &Receiver) -> Result {
	let fresh = Receiver::generate()?;
	let key = fresh.pushkey();
	let padded = format!("{key}=");
	let pushkey = key.as_str();
	let auth = fresh.auth();
	let url = h.push.url(ENDPOINT);
	let plain = url.replacen("https:", "http:", 1);
	let payload = |len: usize| json!({ "x": "x".repeat(len.saturating_sub(8)) });
	let with_payload = |payload| json!({ "url": url, "auth": auth, "default_payload": payload });
	let cases = [
		("a padded pushkey", padded.as_str(), json!({ "url": url, "auth": auth })),
		("an http URL", pushkey, json!({ "url": plain, "auth": auth })),
		("an unparsable URL", pushkey, json!({ "url": "not a url", "auth": auth })),
		("a 64-byte pushkey", SHORT_PUSHKEY, json!({ "url": url, "auth": auth })),
		("an off-curve pushkey", OFF_CURVE_PUSHKEY, json!({ "url": url, "auth": auth })),
		("a 15-byte secret", pushkey, json!({ "url": url, "auth": SHORT_AUTH })),
		("no secret", pushkey, json!({ "url": url })),
		("a 1025-byte default_payload", pushkey, with_payload(payload(1025))),
		("a default_payload that is no object", pushkey, with_payload(json!("x"))),
	];

	for (case, pushkey, data) in cases {
		let status = set(&h.alice, &pusher("webpush", pushkey, &data)).await?;

		assert_eq!(status, (StatusCode::BAD_REQUEST, invalid_param()), "{case}");
		assert!(h.push.none_yet(), "{case} was pushed a token");
		assert!(row(h, pushkey).await.is_err(), "{case} was stored");
	}

	let largest = with_payload(payload(1024));
	let status = set(&h.alice, &pusher("webpush", pushkey, &largest)).await?;

	assert_eq!(status, (StatusCode::CREATED, None), "a 1024-byte default_payload");

	activation(h, &fresh, ENDPOINT).await?;

	let shared = subscription.pushkey();
	let data = json!({ "url": url, "auth": SHORT_AUTH });
	let status = set(&h.bob, &pusher("webpush", &shared, &data)).await?;

	assert_eq!(status, (StatusCode::BAD_REQUEST, invalid_param()), "bob's refusal");
	assert!(row(h, &shared).await.is_ok(), "bob's refused pusher evicted alice's");

	Ok(())
}

/// A push service answering that the subscription is gone fails the
/// registration with 400 `M_INVALID_PARAM`, and deletes the pusher.
///
/// The client learns at once that the subscription is dead.
#[tracing::instrument(level = "debug", skip_all)]
async fn gone_subscription_fails(h: &mut Harness<'_>) -> Result {
	let gone = Receiver::generate()?;
	let url = h.push.url(ENDPOINT);

	h.push.reply(StatusCode::GONE, []);

	let status = set(&h.alice, &web_push("webpush", &gone, &url)).await?;

	h.push.reply(StatusCode::CREATED, []);

	refused_as_gone(h, status, &gone.pushkey()).await
}

/// Checks a registration the push service answered as gone.
///
/// It is refused with 400 `M_INVALID_PARAM` after one activation push, and its
/// pusher is no longer listed.
#[tracing::instrument(level = "debug", skip_all)]
async fn refused_as_gone(
	h: &mut Harness<'_>,
	status: (StatusCode, Option<String>),
	pushkey: &str,
) -> Result {
	assert_eq!(status, (StatusCode::BAD_REQUEST, invalid_param()));
	assert_eq!(h.push.next().await?.target(), ENDPOINT, "the activation push went out");
	assert!(!listed(h, pushkey).await?, "the pusher was kept");

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn listed(h: &Harness<'_>, pushkey: &str) -> Result<bool> {
	Ok(listed_pusher(&h.alice, pushkey).await?.is_some())
}

/// Finds one of this client's pushers in its listing.
///
/// A listing with no `pushers` array fails.
#[tracing::instrument(level = "debug", skip_all)]
async fn listed_pusher(client: &Client<'_>, pushkey: &str) -> Result<Option<Value>> {
	let listed = client.get("pushers").await?;
	let pushers = listed["pushers"]
		.as_array()
		.ok_or_else(|| err!("the listing has no pushers: {listed}"))?;

	Ok(pushers
		.iter()
		.find(|pusher| pusher["pushkey"] == pushkey)
		.cloned())
}

/// A push service that answers the subscription is gone but never finishes the
/// body still fails the registration, once the deadline cuts the body off.
///
/// The status came first, so waiting on the body must not lose it.
#[tracing::instrument(level = "debug", skip_all)]
async fn stalled_gone_still_fails(h: &mut Harness<'_>) -> Result {
	let gone = Receiver::generate()?;
	let url = h.push.url(ENDPOINT);

	h.push.stall(StatusCode::GONE);

	let status = set(&h.alice, &web_push("webpush", &gone, &url)).await?;

	h.push.reply(StatusCode::CREATED, []);

	refused_as_gone(h, status, &gone.pushkey()).await
}

/// The activation push follows no redirect, and the registration still awaits
/// activation.
///
/// A push service has no reason to redirect, so a redirect is a failure.
#[tracing::instrument(level = "debug", skip_all)]
async fn redirect_not_followed(h: &mut Harness<'_>) -> Result {
	let redirected = Receiver::generate()?;
	let url = h.push.url(ENDPOINT);
	let elsewhere = HeaderValue::try_from(h.push.url("/elsewhere"))?;

	h.push
		.reply(StatusCode::TEMPORARY_REDIRECT, [(LOCATION, elsewhere)]);

	let status = set(&h.alice, &web_push("webpush", &redirected, &url)).await?;

	h.push.reply(StatusCode::CREATED, []);

	assert_eq!(status, (StatusCode::CREATED, None));
	assert_eq!(h.push.next().await?.target(), ENDPOINT, "the activation push went out");
	assert!(h.push.none_yet(), "the redirect was followed");

	Ok(())
}

/// A registration posted with no `Content-Type` is read as JSON.
///
/// Some service workers send the body without the header.
#[tracing::instrument(level = "debug", skip_all)]
async fn no_content_type(h: &mut Harness<'_>) -> Result {
	let untyped = Receiver::generate()?;
	let url = h.push.url(ENDPOINT);
	let body = to_vec(&web_push("webpush", &untyped, &url))?;
	let response = h
		.services
		.client
		.clients
		.default
		.post(h.alice.url("pushers/set"))
		.bearer_auth(ALICE_TOKEN)
		.body(body)
		.send()
		.await?;

	assert_eq!(response.status(), StatusCode::CREATED);

	activation(h, &untyped, ENDPOINT).await?;

	Ok(())
}

/// Takes the next push, checks it is an activation push to the subscription at
/// `path`, and returns its token.
///
/// The plaintext is exactly the app and the token, and the `Authorization`
/// header is a VAPID token naming the server's public key.
#[tracing::instrument(level = "debug", skip_all)]
async fn activation(h: &mut Harness<'_>, subscription: &Receiver, path: &str) -> Result<String> {
	let push = h.push.next().await?;
	let public = h
		.services
		.pusher
		.vapid_public_key()
		.ok_or_else(|| err!("Web Push is off"))?;

	let authorization = header(&push, &AUTHORIZATION);
	let challenge: Value = from_slice(&subscription.decrypt(&push.body)?)?;
	let token = challenge["ack_token"]
		.as_str()
		.unwrap_or_default()
		.to_owned();

	assert_eq!(push.method, Method::POST);
	assert_eq!(push.target(), path);
	assert_eq!(header(&push, &CONTENT_ENCODING), "aes128gcm");
	assert_eq!(header(&push, &CONTENT_TYPE), "application/octet-stream");
	assert_eq!(header(&push, &HeaderName::from_static("ttl")), "300");
	assert_eq!(header(&push, &HeaderName::from_static("urgency")), "high");
	assert!(authorization.starts_with("vapid t="), "{authorization}");
	assert!(authorization.ends_with(&format!(", k={public}")), "{authorization}");
	assert_eq!(challenge, json!({ "app_id": APP_ID, "ack_token": token }));
	assert_eq!(token.len(), 32, "{token}");
	assert!(token.bytes().all(|b| b.is_ascii_alphanumeric()), "{token}");

	Ok(token)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn gone_replacement_keeps_the_other_account(h: &mut Harness<'_>) -> Result {
	let subscription = Receiver::generate()?;
	let pushkey = subscription.pushkey();
	let url = h.push.url(ENDPOINT);

	set(&h.alice, &web_push("webpush", &subscription, &url)).await?;

	activation(h, &subscription, ENDPOINT).await?;

	acknowledge(h, &pushkey).await?;

	let active = listed_pusher(&h.alice, &pushkey).await?;
	let moved = h.push.url(MOVED);

	h.push.reply(StatusCode::GONE, []);

	let status = set(&h.bob, &web_push("webpush", &subscription, &moved)).await?;

	h.push.reply(StatusCode::CREATED, []);
	assert_eq!(h.push.next().await?.target(), MOVED);
	assert_eq!(status, (StatusCode::BAD_REQUEST, invalid_param()));
	assert!(listed_pusher(&h.bob, &pushkey).await?.is_none());
	assert_eq!(listed_pusher(&h.alice, &pushkey).await?, active);

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn acknowledged_repost_evicts_after_append(h: &mut Harness<'_>) -> Result {
	let subscription = Receiver::generate()?;
	let pushkey = subscription.pushkey();
	let url = h.push.url(ENDPOINT);
	let body = || web_push("webpush", &subscription, &url);

	set(&h.alice, &body()).await?;

	activation(h, &subscription, ENDPOINT).await?;

	acknowledge(h, &pushkey).await?;
	set(&h.bob, &with(body(), "append", json!(true))).await?;
	activation(h, &subscription, ENDPOINT).await?;
	assert!(listed(h, &pushkey).await?, "append evicted alice");
	assert!(listed_pusher(&h.bob, &pushkey).await?.is_some());

	let status = set(&h.alice, &body()).await?;

	assert_eq!(status, (StatusCode::OK, None));
	assert!(h.push.none_yet());
	assert!(listed(h, &pushkey).await?);
	assert!(listed_pusher(&h.bob, &pushkey).await?.is_none());

	Ok(())
}

/// A registration of either Web Push name without `append` evicts another
/// user's pusher of the other name on the same subscription and app.
///
/// Both names are one kind, so the subscription stays with one user.
#[tracing::instrument(level = "debug", skip_all)]
async fn spellings_evict_each_other(h: &mut Harness<'_>) -> Result {
	let stable = "webpush";
	let unstable = "org.matrix.msc4174.webpush";

	evicted_by(h, unstable, stable).await?;
	evicted_by(h, stable, unstable).await
}

/// Activates alice's pusher of the first name, registers bob's of the second
/// on its subscription, and checks bob's replaced it.
///
/// Bob's awaits its own activation, listed under the name he sent.
#[tracing::instrument(level = "debug", skip_all)]
async fn evicted_by(h: &mut Harness<'_>, first: &str, second: &str) -> Result {
	let subscription = Receiver::generate()?;
	let pushkey = subscription.pushkey();
	let url = h.push.url(ENDPOINT);
	let status = set(&h.alice, &web_push(first, &subscription, &url)).await?;

	assert_eq!(status, (StatusCode::CREATED, None), "alice's {first}");

	activation(h, &subscription, ENDPOINT).await?;

	acknowledge(h, &pushkey).await?;

	let status = set(&h.bob, &web_push(second, &subscription, &url)).await?;

	activation(h, &subscription, ENDPOINT).await?;

	let bobs = listed_pusher(&h.bob, &pushkey).await?;
	let bobs_state = bobs
		.as_ref()
		.map(|pusher| (pusher["kind"].as_str(), pusher["activated"].as_bool()));

	assert_eq!(status, (StatusCode::CREATED, None), "bob's {second}");
	assert!(!listed(h, &pushkey).await?, "alice's {first} pusher was kept");
	assert_eq!(bobs_state, Some((Some(second), None)), "{bobs:?}");

	Ok(())
}

/// Marks alice's pusher acknowledged, as the client's acknowledgement does.
///
/// Its token goes with it, so only a registration can issue another.
#[tracing::instrument(level = "debug", skip_all)]
async fn acknowledge(h: &Harness<'_>, pushkey: &str) -> Result {
	let row = row(h, pushkey).await?;
	let acknowledged: Map<String, Value> = row
		.as_object()
		.into_iter()
		.flatten()
		.filter(|(key, _)| !key.starts_with("webpush_token"))
		.map(|(key, value)| (key.clone(), value.clone()))
		.chain([("webpush_acked".to_owned(), Value::Bool(true))])
		.collect();

	h.services.db["senderkey_pusher"].put_raw((&h.alice_id, pushkey), to_vec(&acknowledged)?);

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn row(h: &Harness<'_>, pushkey: &str) -> Result<Value> {
	let row = h.services.db["senderkey_pusher"]
		.qry(&(&h.alice_id, pushkey))
		.await?;

	Ok(from_slice(&row)?)
}

/// Posts a registration as this client.
///
/// It returns the status, with the errcode of a refusal.
#[tracing::instrument(level = "debug", skip_all)]
async fn set(client: &Client<'_>, body: &Value) -> Result<(StatusCode, Option<String>)> {
	let response = client
		.post_url(&client.url("pushers/set"), body)
		.await?;

	let status = response.status();
	let answer: Value = response.json().await?;
	let errcode = answer["errcode"].as_str().map(ToOwned::to_owned);

	Ok((status, errcode))
}

fn web_push(kind: &str, subscription: &Receiver, url: &str) -> Value {
	let data = json!({ "url": url, "auth": subscription.auth() });

	pusher(kind, &subscription.pushkey(), &data)
}

fn pusher(kind: &str, pushkey: &str, data: &Value) -> Value {
	json!({
		"kind": kind,
		"app_id": APP_ID,
		"pushkey": pushkey,
		"app_display_name": "Tuwunel Test",
		"device_display_name": "Browser",
		"lang": "en",
		"data": data,
	})
}

fn header<'a>(push: &'a Captured, name: &HeaderName) -> &'a str {
	push.headers
		.get(name)
		.and_then(|value| value.to_str().ok())
		.unwrap_or_default()
}

fn invalid_param() -> Option<String> { "M_INVALID_PARAM".to_owned().into() }
