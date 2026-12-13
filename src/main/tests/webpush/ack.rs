//! Tests Web Push activation through `/pushers/ack` against a TLS push
//! service.
//!
//! One boot runs every case in turn, each taking the pushes it caused.

use axum::http::StatusCode;
use serde_json::{Value, json, to_vec};
use tuwunel_core::{Result, utils::webpush::Receiver};
use tuwunel_service::Services;

use super::{
	client::{Client, register},
	fixture::boot,
	harness::{
		APP_ID, Answer, ENDPOINT, Harness, MOVED, activation, answer, row, set, web_push, with,
	},
	push_service::PushService,
};

const ALICE_TOKEN: &str = "webpush-ack-alice-token-0000000001";

const BOB_TOKEN: &str = "webpush-ack-bob-token-000000000001";

const UNKNOWN: &str = "ORG.MATRIX.MSC4174_UNKNOWN_ACTIVATION_TOKEN";

const EXPIRED: &str = "ORG.MATRIX.MSC4174_EXPIRED_ACTIVATION_TOKEN";

/// A client posting back the token pushed to its subscription activates the
/// pusher, and the listing reports it.
///
/// A token only activates the pusher awaiting it, for the account that
/// registered it, before it lapses; anything else is refused.
#[test]
fn acknowledgement() -> Result {
	let options = [
		"logging.enable=false",
		"network.http.allow_invalid_tls_certificates=true",
		"network.http.ip_range_denylist=[]",
	];

	boot("webpush-ack", options, exercise)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	let alice_id = register(services, "webpushackalice", ALICE_TOKEN).await?;

	register(services, "webpushackbob", BOB_TOKEN).await?;

	let push = PushService::start(services).await?;
	let h = &mut Harness {
		services,
		alice: Client { services, base, token: ALICE_TOKEN },
		alice_id,
		bob: Client { services, base, token: BOB_TOKEN },
		push,
	};

	let subscription = Receiver::generate()?;

	activates(h, &subscription).await?;
	moved_url_deactivates(h, &subscription).await?;
	recreate_needs_activation(h, &subscription).await?;
	outcomes(h).await?;
	expired_token_refused(h).await?;
	stale_token_does_not_clobber(h).await?;
	reregistration_replaces_the_token(h).await
}

/// The token activates the pusher once: the listing reports it, posting the
/// pusher again pushes nothing, and the same token again is unknown.
///
/// The acknowledgement drops the token, so it cannot activate twice.
#[tracing::instrument(level = "debug", skip_all)]
async fn activates(h: &mut Harness<'_>, subscription: &Receiver) -> Result {
	let pushkey = subscription.pushkey();
	let url = h.push.url(ENDPOINT);
	let body = web_push("webpush", subscription, &url);

	assert_eq!(set(&h.alice, &body).await?, (StatusCode::CREATED, None));

	let token = activation(h, subscription, ENDPOINT).await?;

	assert_eq!(activated(&h.alice, &pushkey).await?, Some(json!(false)));

	activate(h, &pushkey, &token).await?;

	assert_eq!(ack(&h.alice, APP_ID, &token).await?, unknown(), "acknowledged again");
	assert_eq!(set(&h.alice, &body).await?, (StatusCode::OK, None), "posted again");
	assert!(h.push.none_yet(), "an activated pusher was pushed a token");

	Ok(())
}

/// Reads the `activated` the listing reports for one of this client's pushers.
///
/// `None` when the pusher is not listed or reports none.
#[tracing::instrument(level = "debug", skip_all)]
async fn activated(client: &Client<'_>, pushkey: &str) -> Result<Option<Value>> {
	let listed = client.get("pushers").await?;
	let activated = listed["pushers"]
		.as_array()
		.into_iter()
		.flatten()
		.find(|listed| listed["pushkey"] == pushkey)
		.and_then(|listed| listed.get("activated").cloned());

	Ok(activated)
}

/// Acknowledges a token as alice, and checks the pusher now lists as
/// activated.
///
/// The listing reads the acknowledgement back from the pusher's row.
#[tracing::instrument(level = "debug", skip_all)]
async fn activate(h: &Harness<'_>, pushkey: &str, token: &str) -> Result {
	assert_eq!(ack(&h.alice, APP_ID, token).await?, (StatusCode::OK, None));
	assert_eq!(activated(&h.alice, pushkey).await?, Some(json!(true)));

	Ok(())
}

/// Posts an acknowledgement as this client.
///
/// It returns the status, with the errcode of a refusal.
#[tracing::instrument(level = "debug", skip_all)]
async fn ack(client: &Client<'_>, app_id: &str, token: &str) -> Result<Answer> {
	let url = client.client_url("unstable/org.matrix.msc4174/", "pushers/ack");
	let body = json!({ "app_id": app_id, "ack_token": token });

	answer(client, &url, &body).await
}

fn unknown() -> Answer { (StatusCode::BAD_REQUEST, UNKNOWN.to_owned().into()) }
/// An activated pusher posted with another URL lists as not activated until
/// its new token is acknowledged.
///
/// The acknowledgement proved the old subscription, not the new one.
#[tracing::instrument(level = "debug", skip_all)]
async fn moved_url_deactivates(h: &mut Harness<'_>, subscription: &Receiver) -> Result {
	let pushkey = subscription.pushkey();
	let moved = h.push.url(MOVED);
	let status = set(&h.alice, &web_push("webpush", subscription, &moved)).await?;

	assert_eq!(status, (StatusCode::CREATED, None));
	assert_eq!(activated(&h.alice, &pushkey).await?, Some(json!(false)));

	let token = activation(h, subscription, MOVED).await?;

	activate(h, &pushkey, &token).await
}

/// A deleted pusher registered again with the same URL and secret awaits
/// activation again.
///
/// Deleting the pusher deletes its acknowledgement with it.
#[tracing::instrument(level = "debug", skip_all)]
async fn recreate_needs_activation(h: &mut Harness<'_>, subscription: &Receiver) -> Result {
	let pushkey = subscription.pushkey();
	let moved = h.push.url(MOVED);
	let body = web_push("webpush", subscription, &moved);
	let delete = json!({ "kind": null, "app_id": APP_ID, "pushkey": pushkey });

	assert_eq!(set(&h.alice, &delete).await?, (StatusCode::OK, None), "deleted");
	assert_eq!(set(&h.alice, &body).await?, (StatusCode::CREATED, None), "created");
	assert_eq!(activated(&h.alice, &pushkey).await?, Some(json!(false)));

	activation(h, subscription, MOVED).await?;

	Ok(())
}

/// Refused acknowledgements leave the pusher awaiting activation.
///
/// An unknown app is `M_NOT_FOUND`, a wrong token is unknown, and another
/// account posting the token finds no pusher; the token then still activates.
#[tracing::instrument(level = "debug", skip_all)]
async fn outcomes(h: &mut Harness<'_>) -> Result {
	let (fresh, token) = registered(h).await?;
	let pushkey = fresh.pushkey();
	let not_found = (StatusCode::NOT_FOUND, "M_NOT_FOUND".to_owned().into());

	assert_eq!(ack(&h.alice, "org.example.other", &token).await?, not_found, "another app");
	assert_eq!(ack(&h.alice, APP_ID, "wrong").await?, unknown(), "a wrong token");
	assert_eq!(ack(&h.bob, APP_ID, &token).await?, not_found, "another account");
	assert_eq!(activated(&h.alice, &pushkey).await?, Some(json!(false)));

	activate(h, &pushkey, &token).await
}

/// Registers a new subscription as alice and returns it with the token pushed
/// to it.
///
/// The registration awaits activation, so it answers 201.
#[tracing::instrument(level = "debug", skip_all)]
async fn registered(h: &mut Harness<'_>) -> Result<(Receiver, String)> {
	let fresh = Receiver::generate()?;
	let url = h.push.url(ENDPOINT);
	let status = set(&h.alice, &web_push("webpush", &fresh, &url)).await?;

	assert_eq!(status, (StatusCode::CREATED, None));

	let token = activation(h, &fresh, ENDPOINT).await?;

	Ok((fresh, token))
}

/// A token past its expiry is refused as expired, and the pusher stays
/// awaiting activation.
///
/// The client recovers by registering again for a fresh token.
#[tracing::instrument(level = "debug", skip_all)]
async fn expired_token_refused(h: &mut Harness<'_>) -> Result {
	let (fresh, token) = registered(h).await?;
	let pushkey = fresh.pushkey();
	let lapsed = with(row(h, &pushkey).await?, "webpush_token_expires", json!(1));

	h.services.db["senderkey_pusher"].put_raw((&h.alice_id, pushkey.as_str()), to_vec(&lapsed)?);

	let expired = (StatusCode::BAD_REQUEST, EXPIRED.to_owned().into());

	assert_eq!(ack(&h.alice, APP_ID, &token).await?, expired);
	assert_eq!(activated(&h.alice, &pushkey).await?, Some(json!(false)));

	Ok(())
}

/// A token pushed to a subscription the pusher has since moved from is unknown,
/// and leaves the pusher activated by the new one.
///
/// A late acknowledgement must not activate a subscription the pusher no
/// longer sends to.
#[tracing::instrument(level = "debug", skip_all)]
async fn stale_token_does_not_clobber(h: &mut Harness<'_>) -> Result {
	let (fresh, earlier) = registered(h).await?;
	let pushkey = fresh.pushkey();
	let moved = h.push.url(MOVED);

	set(&h.alice, &web_push("webpush", &fresh, &moved)).await?;

	let current = activation(h, &fresh, MOVED).await?;

	activate(h, &pushkey, &current).await?;

	assert_eq!(ack(&h.alice, APP_ID, &earlier).await?, unknown(), "the earlier token");
	assert_eq!(activated(&h.alice, &pushkey).await?, Some(json!(true)));

	Ok(())
}

/// Registering the same subscription again before acknowledging replaces the
/// token: the earlier one is unknown and the new one activates.
///
/// Only the token last pushed proves the subscription as now registered.
#[tracing::instrument(level = "debug", skip_all)]
async fn reregistration_replaces_the_token(h: &mut Harness<'_>) -> Result {
	let (fresh, earlier) = registered(h).await?;
	let pushkey = fresh.pushkey();
	let url = h.push.url(ENDPOINT);
	let status = set(&h.alice, &web_push("webpush", &fresh, &url)).await?;

	assert_eq!(status, (StatusCode::CREATED, None));

	let current = activation(h, &fresh, ENDPOINT).await?;

	assert_eq!(ack(&h.alice, APP_ID, &earlier).await?, unknown(), "the earlier token");

	activate(h, &pushkey, &current).await
}
