use std::{
	io::{Error as IoError, ErrorKind as IoErrorKind},
	time::Duration,
};

use aws_lc_rs::signature::{ECDSA_P256_SHA256_FIXED, UnparsedPublicKey};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD as b64};
use http::{HeaderValue, StatusCode};
use ruma::{
	api::{
		client::push::{WebPushPusherData, set_pusher::v3::PusherAction},
		error::ErrorKind,
	},
	device_id, server_name,
};
use serde_json::{Value as JsonValue, from_slice, from_value, json, to_vec};
use tokio::time::timeout;
use tuwunel_core::{
	Error, Result, config::Figment, err, result::NotFound, utils::webpush::Receiver,
};
use tuwunel_database::deserialize_from_slice;
use url::Url;

use super::{
	Answer,
	ack::Acked,
	push::Verdict,
	vapid::{KEY, LIFETIME, MARGIN, Token, Vapid, subject},
};
use crate::{
	Services,
	test_utils::{alice, bob, fixture, phased_fixture},
};

/// The application server's private key in RFC 8291 Appendix A.
const AS_PRIVATE: &str = "yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw";

/// The public key of [`AS_PRIVATE`].
const AS_PUBLIC: &str =
	"BP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A8";

/// The `global` key under which phase 0 keeps the public key it served, for
/// phase 1 to compare.
const SERVED: &[u8] = b"test_vapid_public";

/// The time the token tests sign at, in seconds.
const NOW: u64 = 1_800_000_000;

/// When a token signed at [`NOW`] is signed anew.
const REFRESH_AT: u64 = NOW + LIFETIME - MARGIN;

/// The subject the test server signs with: no contact and no client URL.
const SUBJECT: &str = "https://localhost";

const PUSH: &str = "https://push.example:8443/a/b?c=1";

const ORIGIN: &str = "https://push.example:8443";

const PUSHKEY: &str = "webpush-pushkey";

/// A generated key is stored and served unchanged after a restart.
#[tokio::test]
async fn generated_key_reloads_unchanged() -> Result {
	let Some((phase, fixture)) = phased_fixture(2, |_| Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let global = &services.db["global"];
	let public = public_key(services);

	if phase == 0 {
		assert_eq!(global.get_blocking(KEY)?.len(), 32, "the key is a P-256 scalar");
		global.insert(SERVED, public);

		return services.db.engine.sync();
	}

	assert_eq!(public.as_bytes(), &*global.get_blocking(SERVED)?, "the key is kept");

	Ok(())
}

/// A stored scalar is the key served, whoever wrote it.
#[tokio::test]
async fn seeded_scalar_serves_its_point() -> Result {
	let Some((phase, fixture)) = phased_fixture(2, |_| Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	if phase == 0 {
		return seed_key(services, &decode(AS_PRIVATE));
	}

	assert_eq!(public_key(services), AS_PUBLIC, "the seeded key's point is served");

	Ok(())
}

/// A stored key that is not a P-256 scalar turns Web Push off and is never
/// replaced, since a new key would orphan every subscription.
#[tokio::test]
async fn invalid_key_turns_web_push_off_and_is_kept() -> Result {
	let Some((phase, fixture)) = phased_fixture(2, |_| Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let global = &services.db["global"];

	if phase == 0 {
		return seed_key(services, &[0; 32]);
	}

	let authorization = services
		.pusher
		.vapid_authorization(&Url::parse(PUSH)?)
		.await;

	assert_eq!(services.pusher.vapid_public_key(), None, "Web Push is off");
	assert!(authorization.is_err(), "and signs nothing");
	assert_eq!(&*global.get_blocking(KEY)?, [0_u8; 32], "the stored key is kept");

	Ok(())
}

/// A failed read of the key propagates and generates nothing, even when the
/// storage error reports a file not found.
///
/// Only the database's absent-key error may generate a key; replacing the key
/// over a storage fault would orphan every subscription.
#[tokio::test]
async fn storage_fault_never_replaces_the_key() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let global = &services.db["global"];
	let stored = global.get_blocking(KEY)?.to_vec();
	let fault = Error::Io(IoError::from(IoErrorKind::NotFound));

	assert!(Vapid::adopt(global, Err::<&[u8], _>(fault)).is_err(), "the fault propagates");
	assert_eq!(*global.get_blocking(KEY)?, stored, "and the key is unchanged");

	Ok(())
}

/// A token verifies under the served key.
///
/// It claims the push service's origin, a twelve hour expiry and the server's
/// subject, and another origin gets its own token.
#[tokio::test]
async fn authorization_signs_per_origin() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let header = authorization(services, PUSH, NOW).await?;
	let other = authorization(services, "https://other.example/a", NOW).await?;
	let (token, key) = credentials(&header);
	let (signed, signature) = token
		.rsplit_once('.')
		.expect("the token is signed");

	let claims = claims(&header)?;
	let expected = json!({ "aud": ORIGIN, "exp": NOW + LIFETIME, "sub": SUBJECT });

	assert_eq!(key, public_key(services), "the header names the served key");
	UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, decode(key))
		.verify(signed.as_bytes(), &decode(signature))
		.expect("the token verifies under the served key");

	assert_eq!(claims, expected, "the claims");
	assert_ne!(other, header, "another origin gets another token");

	Ok(())
}

/// The audience is the push service origin's Unicode serialization (RFC 8292
/// §2), so an internationalized host is not claimed in its ASCII form.
#[tokio::test]
async fn audience_is_the_unicode_origin() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let header = authorization(&fixture.services, "https://bücher.example/push", NOW).await?;
	let claims = claims(&header)?;

	assert_eq!(claims["aud"], "https://bücher.example", "the claims: {claims}");

	Ok(())
}

/// A second request to the same origin reuses the stored token.
///
/// ES256 signatures are randomized, so an equal header was not signed anew.
#[tokio::test]
async fn vapid_token_reused_from_the_column() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let first = authorization(services, PUSH, NOW).await?;
	let second = authorization(services, "https://push.example:8443/other", NOW + 1).await?;

	assert_eq!(second, first, "the origin's token is reused");

	Ok(())
}

/// A stored token signed with another subject or another key is replaced.
///
/// Either can change while a token lives: the operator edits the contacts, or
/// restores another key.
#[tokio::test]
async fn vapid_token_resigned_on_mismatch() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let public = public_key(services);
	let stale = "vapid t=stale, k=stale";

	for token in [
		(REFRESH_AT, public, "mailto:former@example.org", stale),
		(REFRESH_AT, AS_PUBLIC, SUBJECT, stale),
	] {
		services.db["origin_vapidtoken"].raw_put(ORIGIN, token);

		let header = authorization(services, PUSH, NOW).await?;

		assert_ne!(header, stale, "a fresh token is signed for {token:?}");
		assert_eq!(stored(services).await?.3, header, "and replaces the row");
	}

	Ok(())
}

/// A token is reused until its refresh time, then signed anew.
///
/// The refresh time sits a minute before expiry, so no token handed out is
/// about to lapse.
#[tokio::test]
async fn vapid_token_resigned_near_expiry() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let first = authorization(services, PUSH, NOW).await?;
	let before = authorization(services, PUSH, REFRESH_AT - 1).await?;
	let at = authorization(services, PUSH, REFRESH_AT).await?;

	assert_eq!(before, first, "the token is reused until its refresh time");
	assert_ne!(at, first, "and signed anew from it");

	Ok(())
}

/// The row holds the refresh time, the key, the subject and the header.
///
/// The bytes are pinned to the codec's tuple layout, since a change to it
/// needs a new column name.
#[tokio::test]
async fn vapid_token_row_round_trip() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let header = authorization(services, PUSH, NOW).await?;
	let public = public_key(services);
	let row = row(services).await?;
	let layout = [
		REFRESH_AT.to_be_bytes().as_slice(),
		&[0xFF],
		public.as_bytes(),
		&[0xFF],
		SUBJECT.as_bytes(),
		&[0xFF],
		header.as_bytes(),
	]
	.concat();

	let token: Token<'_> = deserialize_from_slice(&row)?;

	assert_eq!(row, layout, "the row's bytes");
	assert_eq!(token, (REFRESH_AT, public, SUBJECT, text(&header)), "the decoded row");

	Ok(())
}

/// The subject is the first admin contact's email, else the client URL's
/// origin, else the server name.
///
/// An admin contact without an email address is passed over.
#[test]
fn subject_prefers_admin_email_then_client_then_server_name() -> Result {
	let server_name = server_name!("example.org");
	let admin = from_value(json!({
		"client": "https://matrix.example.org/base",
		"support_contact": {
			"a": { "role": "m.role.security", "email_address": "security@example.org" },
			"b": { "role": "m.role.admin", "matrix_id": "@admin:example.org" },
			"c": { "role": "m.role.admin", "email_address": "admin@example.org" },
		},
	}))?;

	let client = from_value(json!({
		"client": "https://matrix.example.org/base",
		"support_contact": {
			"a": { "role": "m.role.security", "email_address": "security@example.org" },
		},
	}))?;

	let nothing = from_value(json!({}))?;

	assert_eq!(subject(&admin, server_name), "mailto:admin@example.org");
	assert_eq!(subject(&client, server_name), "https://matrix.example.org");
	assert_eq!(subject(&nothing, server_name), "https://example.org");

	Ok(())
}

/// Each class of push service status means what RFC 8030 and RFC 8292 make of
/// it.
///
/// 403 is a subscription bound to another VAPID key, so it is gone too. Only a
/// 429 carries the `Retry-After`, and only a status to retry is kept.
#[test]
fn verdict_table() {
	let wait = Some(Duration::from_secs(30));
	let table = [
		(StatusCode::OK, Verdict::Delivered),
		(StatusCode::CREATED, Verdict::Delivered),
		(StatusCode::ACCEPTED, Verdict::Delivered),
		(StatusCode::NOT_FOUND, Verdict::Gone),
		(StatusCode::GONE, Verdict::Gone),
		(StatusCode::FORBIDDEN, Verdict::Gone),
		(StatusCode::TOO_MANY_REQUESTS, Verdict::Throttled(wait)),
		(StatusCode::BAD_REQUEST, Verdict::Refused),
		(StatusCode::UNAUTHORIZED, Verdict::Refused),
		(StatusCode::PAYLOAD_TOO_LARGE, Verdict::Refused),
		(StatusCode::TEMPORARY_REDIRECT, Verdict::Failed(StatusCode::TEMPORARY_REDIRECT)),
		(StatusCode::REQUEST_TIMEOUT, Verdict::Failed(StatusCode::REQUEST_TIMEOUT)),
		(
			StatusCode::INTERNAL_SERVER_ERROR,
			Verdict::Failed(StatusCode::INTERNAL_SERVER_ERROR),
		),
		(
			StatusCode::SERVICE_UNAVAILABLE,
			Verdict::Failed(StatusCode::SERVICE_UNAVAILABLE),
		),
	];

	for (status, verdict) in table {
		let answer = Answer { status, retry_after: wait };

		assert_eq!(Verdict::from(answer), verdict, "{status}");
	}
}

/// A pusher posted under either Web Push kind whose data lacks the secret is
/// refused, and nothing is stored.
///
/// Such data does not parse as a Web Push pusher, so the refusal must not
/// depend on it having parsed.
#[tokio::test]
async fn malformed_data_is_refused() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	for kind in ["webpush", "org.matrix.msc4174.webpush"] {
		let action = registration(kind, PUSHKEY, &json!({ "url": PUSH }))?;

		refuses(&fixture.services, &action, PUSHKEY, kind).await?;
	}

	Ok(())
}

fn registration(kind: &str, pushkey: &str, data: &JsonValue) -> Result<PusherAction> {
	Ok(from_value(pusher_json(kind, pushkey, data))?)
}

fn pusher_json(kind: &str, pushkey: &str, data: &JsonValue) -> JsonValue {
	json!({
		"kind": kind,
		"app_id": "org.example.app",
		"pushkey": pushkey,
		"app_display_name": "Tuwunel Test",
		"device_display_name": "Browser",
		"lang": "en",
		"data": data,
	})
}

/// Posts a registration as alice that the server must refuse.
///
/// The refusal is `M_INVALID_PARAM`, and nothing is stored under the pushkey.
#[tracing::instrument(level = "debug", skip_all)]
async fn refuses(
	services: &Services,
	action: &PusherAction,
	pushkey: &str,
	case: &str,
) -> Result {
	let refusal = services
		.pusher
		.set_pusher(alice(), device_id!("BROWSER"), action)
		.await
		.err()
		.ok_or_else(|| err!("{case} was accepted"))?;

	let stored = services.pusher.get_pusher(alice(), pushkey).await;

	assert!(matches!(refusal.kind(), ErrorKind::InvalidParam), "{case}: {refusal}");
	assert!(stored.is_err(), "{case} was stored");

	Ok(())
}

/// A Web Push registration is refused while Web Push is off, and the unusable
/// key is kept.
///
/// The subscription itself is valid, so only the unusable key can refuse it.
#[tokio::test]
async fn registration_refused_while_disabled() -> Result {
	let Some((phase, fixture)) = phased_fixture(2, |_| Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let unusable = [7_u8; 31];

	if phase == 0 {
		return seed_key(services, &unusable);
	}

	let subscription = Receiver::generate()?;
	let pushkey = subscription.pushkey();
	let data = json!({ "url": PUSH, "auth": subscription.auth() });
	let action = registration("webpush", &pushkey, &data)?;

	refuses(services, &action, &pushkey, "a valid subscription").await?;

	assert_eq!(&*services.db["global"].get_blocking(KEY)?, unusable, "the key is kept");

	Ok(())
}

#[tokio::test]
async fn only_a_current_registration_can_evict() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let alice = alice();
	let bob = bob();
	let pushers = &services.pusher;
	let rows = &services.db["senderkey_pusher"];
	let index = &services.db["pushkeysender_pusher"];
	let data = json!({ "url": PUSH, "auth": "secret" });
	let row = || with_device(pusher_json("webpush", PUSHKEY, &data));
	let pending = |token| with(row(), "webpush_token", json!(token));

	for (user, token) in [(alice, "current"), (bob, "other")] {
		rows.put_raw((user, PUSHKEY), to_vec(&pending(token))?);
		index.put_raw((PUSHKEY, user), []);
	}

	let pusher = pushers.get_pusher(alice, PUSHKEY).await?;
	let evict =
		|sender, user, token| pushers.evict_webpush_candidate(sender, user, &pusher, Some(token));

	let completions = async {
		evict(alice, bob, "old").await?;
		assert!(rows.qry(&(bob, PUSHKEY)).await.is_ok(), "stale token evicted bob");

		let appended = with(pending("current"), "append", json!(true));

		rows.put_raw((alice, PUSHKEY), to_vec(&appended)?);
		evict(alice, bob, "current").await?;
		assert!(rows.qry(&(bob, PUSHKEY)).await.is_ok(), "append evicted bob");

		let acked = with(row(), "webpush_acked", json!(true));

		rows.put_raw((alice, PUSHKEY), to_vec(&acked)?);
		evict(alice, bob, "current").await?;
		evict(bob, alice, "other").await?;

		Ok::<_, Error>(())
	};

	timeout(Duration::from_secs(5), completions)
		.await
		.expect("eviction waited on its own lock")?;

	assert!(rows.qry(&(bob, PUSHKEY)).await.is_missing(), "early ack kept bob");
	assert!(index.qry(&(PUSHKEY, bob)).await.is_missing());

	let kept = pushers.get_pusher(alice, PUSHKEY).await;

	assert!(kept.is_ok_and(|row| row.activated == Some(true)), "reciprocal eviction");
	index
		.qry(&(PUSHKEY, alice))
		.await
		.expect("alice remains indexed");

	Ok(())
}

/// An eviction that cannot judge the sender's own registration fails and
/// deletes nothing.
///
/// The sender's row names no device, so it cannot say whether it is current.
#[tokio::test]
#[tracing::instrument(level = "debug")]
async fn a_faulty_sender_row_stops_eviction() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let alice = alice();
	let bob = bob();
	let pushers = &fixture.services.pusher;
	let rows = &fixture.services.db["senderkey_pusher"];
	let data = json!({ "url": PUSH, "auth": "secret" });
	let row = with(pusher_json("webpush", PUSHKEY, &data), "webpush_token", json!("current"));

	rows.put_raw((alice, PUSHKEY), to_vec(&row)?);
	rows.put_raw((bob, PUSHKEY), to_vec(&with_device(row))?);
	fixture.services.db["pushkeysender_pusher"].put_raw((PUSHKEY, bob), []);

	let pusher = pushers.get_pusher(alice, PUSHKEY).await?;
	let evicted = pushers
		.evict_pushkey(alice, &pusher, Some("current"))
		.await;

	assert!(evicted.is_err(), "the faulty row read as a registration that cannot evict");
	assert!(rows.qry(&(bob, PUSHKEY)).await.is_ok(), "bob's pusher was deleted");

	Ok(())
}

/// A late `Gone` for an earlier subscription leaves a pusher registered since
/// with another URL or secret, and deletes one still holding it.
///
/// A push service's answer concerns the subscription the push went to, never
/// one registered after it.
#[tokio::test]
async fn gone_after_reregistration_keeps_the_new_binding() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let binding = |url: &str, auth: &str| WebPushPusherData::new(url.into(), auth.into());
	let data = json!({ "url": PUSH, "auth": "secret" });
	let stored = with_device(pusher_json("webpush", PUSHKEY, &data));

	services.db["senderkey_pusher"].put_raw((alice(), PUSHKEY), to_vec(&stored)?);

	for earlier in [binding(ORIGIN, "secret"), binding(PUSH, "earlier")] {
		services
			.pusher
			.delete_pusher_if_bound(alice(), PUSHKEY, &earlier)
			.await?;

		let kept = services.pusher.get_pusher(alice(), PUSHKEY).await;

		assert!(kept.is_ok(), "deleted for {}, {}", earlier.url, earlier.auth);
	}

	services
		.pusher
		.delete_pusher_if_bound(alice(), PUSHKEY, &binding(PUSH, "secret"))
		.await?;

	let deleted = services.pusher.get_pusher(alice(), PUSHKEY).await;

	assert!(deleted.is_err(), "the pusher holding the subscription is deleted");

	Ok(())
}

fn with_device(row: JsonValue) -> JsonValue { with(row, "device_id", json!("BROWSER")) }

fn with(mut row: JsonValue, key: &str, value: JsonValue) -> JsonValue {
	row[key] = value;
	row
}

/// A Web Push pusher lists as activated only when the server recorded its
/// acknowledgement, and every other kind lists no activation.
///
/// A row storing `activated`, an imported row and a row whose data did not
/// parse were never acknowledged here.
#[tokio::test]
async fn listing_reports_only_the_server_activation() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let data = json!({ "url": PUSH, "auth": "secret" });
	let acked = with(pusher_json("webpush", "acked", &data), "webpush_acked", json!(true));
	let claims = with(pusher_json("webpush", "claims", &data), "activated", json!(true));
	let unparsed = pusher_json("webpush", "unparsed", &json!({ "url": PUSH }));
	let unparsed = with(unparsed, "webpush_acked", json!(true));
	let rows = [
		(acked, Some(true)),
		(claims, Some(false)),
		(pusher_json("org.matrix.msc4174.webpush", "imported", &data), Some(false)),
		(unparsed, Some(false)),
		(http_pusher(), None),
	];

	for (row, _) in &rows {
		let pushkey = pushkey(row);

		services.db["senderkey_pusher"].put_raw((alice(), pushkey), to_vec(row)?);
	}

	let listed = services.pusher.get_pushers(alice()).await;

	for (row, activated) in rows {
		let pushkey = pushkey(&row);
		let pusher = services
			.pusher
			.get_pusher(alice(), pushkey)
			.await?;

		let listing = listed
			.iter()
			.find(|pusher| pusher.ids.pushkey == pushkey)
			.map(|pusher| pusher.activated);

		assert_eq!(pusher.activated, activated, "{pushkey}");
		assert_eq!(listing, Some(activated), "{pushkey} listed");
	}

	Ok(())
}

fn http_pusher() -> JsonValue {
	let notify = json!({ "url": "https://push.example/_matrix/push/v1/notify" });

	with_device(pusher_json("http", "http", &notify))
}

fn pushkey(row: &JsonValue) -> &str { row["pushkey"].as_str().unwrap_or_default() }

/// An acknowledgement rewrites only the activation in the pusher's row, and
/// keeps the row's device, `append` and index row.
///
/// Those belong to the registration, which the acknowledgement does not
/// repeat, so the device that registered the pusher still owns it.
#[tokio::test]
async fn acknowledgement_changes_only_activation_keys() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let data = json!({ "url": PUSH, "auth": "secret" });
	let registered = with_device(pusher_json("webpush", PUSHKEY, &data));
	let registered = with(registered, "append", json!(true));

	services.db["senderkey_pusher"].put_raw((alice(), PUSHKEY), to_vec(&awaiting(&registered))?);
	services.db["pushkeysender_pusher"].put_raw((PUSHKEY, alice()), []);
	services
		.pusher
		.ack_pusher(alice(), "org.example.app", "token")
		.await?;

	let row = services.db["senderkey_pusher"]
		.qry(&(alice(), PUSHKEY))
		.await?;

	let indexed = services.db["pushkeysender_pusher"]
		.qry(&(PUSHKEY, alice()))
		.await;

	let owner = services
		.pusher
		.get_pusher_device(alice(), PUSHKEY)
		.await?;

	assert_eq!(from_slice::<JsonValue>(&row)?, with(registered, "webpush_acked", json!(true)));
	assert!(indexed.is_ok(), "the index row is kept");
	assert_eq!(owner, "BROWSER", "the registering device owns the pusher");

	Ok(())
}

fn awaiting(row: &JsonValue) -> JsonValue {
	let row = with(row.clone(), "webpush_token", json!("token"));

	with(row, "webpush_token_expires", json!(u64::MAX))
}

/// The acknowledgement decides on the row read again under its lock: a row
/// holding another token, naming another app or of another kind is stale and
/// stays as it was.
///
/// The token was found without the lock, so a registration may have replaced
/// the row since.
#[tokio::test]
async fn acknowledgement_rereads_the_row() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let app = "org.example.app";
	let data = json!({ "url": PUSH, "auth": "secret" });
	let web_push = awaiting(&with_device(pusher_json("webpush", PUSHKEY, &data)));
	let http = awaiting(&http_pusher());
	let cases = [
		(PUSHKEY, app, "another token"),
		(PUSHKEY, "org.example.other", "token"),
		("http", app, "token"),
		("absent", app, "token"),
	];

	for row in [&web_push, &http] {
		services.db["senderkey_pusher"].put_raw((alice(), pushkey(row)), to_vec(row)?);
	}

	for (pushkey, app, token) in cases {
		let acked = services
			.pusher
			.acknowledge_pusher(alice(), pushkey, app, token)
			.await?;

		assert!(matches!(acked, Acked::Stale), "{pushkey} {app} {token}");
	}

	for row in [web_push, http] {
		let stored = services.db["senderkey_pusher"]
			.qry(&(alice(), pushkey(&row)))
			.await?;

		assert_eq!(from_slice::<JsonValue>(&stored)?, row, "{}", pushkey(&row));
	}

	Ok(())
}

/// A token no pusher awaits is unknown when the app has a pusher of any kind,
/// and the app is not found only when it has none.
///
/// MSC4174 asks only whether a pusher with the app ID exists.
#[tokio::test]
async fn unknown_token_for_an_app_with_any_pusher() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let http = http_pusher();

	services.db["senderkey_pusher"].put_raw((alice(), "http"), to_vec(&http)?);

	for (app, expected) in [
		("org.example.app", ErrorKind::UnstableUnknownActivationToken),
		("org.example.other", ErrorKind::NotFound),
	] {
		let refusal = services
			.pusher
			.ack_pusher(alice(), app, "token")
			.await
			.err()
			.ok_or_else(|| err!("{app} was acknowledged"))?;

		assert_eq!(refusal.kind(), expected, "{app}: {refusal}");
	}

	Ok(())
}

async fn authorization(services: &Services, url: &str, now: u64) -> Result<HeaderValue> {
	services
		.pusher
		.vapid_authorization_at(&Url::parse(url)?, now)
		.await
}

async fn stored(services: &Services) -> Result<(u64, String, String, String)> {
	let row = row(services).await?;
	let (refresh_at, public, subject, header): Token<'_> = deserialize_from_slice(&row)?;

	Ok((refresh_at, public.into(), subject.into(), header.into()))
}

async fn row(services: &Services) -> Result<Vec<u8>> {
	let row = services.db["origin_vapidtoken"]
		.get(ORIGIN)
		.await?;

	Ok(row.to_vec())
}

fn seed_key(services: &Services, scalar: &[u8]) -> Result {
	services.db["global"].insert(KEY, scalar);
	services.db.engine.sync()
}

fn public_key(services: &Services) -> &str {
	services
		.pusher
		.vapid_public_key()
		.expect("Web Push is on")
}

/// The JWT and the public key of a `vapid t=<jwt>, k=<key>` header.
fn credentials(header: &HeaderValue) -> (&str, &str) {
	text(header)
		.strip_prefix("vapid t=")
		.and_then(|rest| rest.split_once(", k="))
		.expect("the header is `vapid t=<jwt>, k=<key>`")
}

fn claims(header: &HeaderValue) -> Result<JsonValue> {
	let (token, _) = credentials(header);
	let claims = token
		.split('.')
		.nth(1)
		.expect("the token has claims");

	Ok(from_slice(&decode(claims))?)
}

fn text(header: &HeaderValue) -> &str { header.to_str().expect("the header is text") }

fn decode(encoded: &str) -> Vec<u8> { b64.decode(encoded).expect("base64url") }
