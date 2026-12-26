//! Signing in while the request carries a token.
//!
//! Only an appservice's own sign-in reads the token. A client that signs in
//! again may still send the one of its ended session.

use std::time::Duration;

use reqwest::RequestBuilder;
use serde_json::{Value, json};
use tuwunel_core::{Result, ruma::UserId, utils::stream::ReadyExt};
use tuwunel_service::{Services, users::NewDevice};

use super::{
	BRIDGE, BRIDGE_TOKEN, POOL_CAP, boot,
	client::{PASSWORD, register},
	register_appservice,
};

const USER_TOKEN: &str = "appservice-user-join-login-user-token";
const LOCKED_TOKEN: &str = "appservice-user-join-login-locked-token";
const EXPIRED_TOKEN: &str = "appservice-user-join-login-expired-token";
const UNKNOWN_TOKEN: &str = "appservice-user-join-login-unknown-token";

const TOKENS: [Option<&str>; 5] = [
	None,
	Some(USER_TOKEN),
	Some(LOCKED_TOKEN),
	Some(EXPIRED_TOKEN),
	Some(UNKNOWN_TOKEN),
];

#[test]
fn sign_in_beside_a_token() -> Result {
	// Every token takes three password attempts, more than the default limits allow.
	let options = [
		"logging.enable=false",
		POOL_CAP,
		"rate_limiting.login.account.burst_count=1000",
		"rate_limiting.login.address.burst_count=1000",
		"rate_limiting.login.failed.burst_count=1000",
	];

	boot("appservice-user-join-login", options, async |services, base| {
		prepare(services).await?;
		by_password(services, base).await?;
		as_an_appservice(services, base).await
	})
}

#[tracing::instrument(level = "debug", skip_all)]
async fn prepare(services: &Services) -> Result {
	let user = register(services, "login_user", USER_TOKEN).await?;
	let locked = register(services, "login_locked", LOCKED_TOKEN).await?;
	let expired = NewDevice {
		access_token: Some(EXPIRED_TOKEN),
		expires_in: Some(Duration::ZERO),
		..Default::default()
	};

	services
		.users
		.create_device(&user, expired)
		.await?;
	services.users.set_locked(&locked, &user);
	register_appservice(services, &BRIDGE).await
}

/// A password sign-in answers for its password alone.
///
/// `/register` still refuses an unknown token.
#[tracing::instrument(level = "debug", skip_all)]
async fn by_password(services: &Services, base: &str) -> Result {
	for token in TOKENS {
		let sign_in = |user, password| {
			let body = json!({
				"type": "m.login.password",
				"identifier": identifier(user),
				"password": password,
			});

			answer(services, base, "login", token, body)
		};

		let (status, body) = sign_in("login_user", PASSWORD).await?;

		assert_eq!(status, 200, "{token:?}: {body}");
		assert_eq!(
			refusal(sign_in("login_user", "wrong").await?),
			(403, json!("M_FORBIDDEN")),
			"{token:?}, a wrong password"
		);

		assert_eq!(
			refusal(sign_in("login_locked", PASSWORD).await?),
			(401, json!("M_USER_LOCKED")),
			"{token:?}, a locked account"
		);
	}

	let body = json!({ "username": "login_new", "password": PASSWORD });
	let registered = answer(services, base, "register", Some(UNKNOWN_TOKEN), body).await?;

	assert_eq!(refusal(registered), (401, json!("M_UNKNOWN_TOKEN")), "a registration");

	Ok(())
}

fn identifier(user: &str) -> Value { json!({ "type": "m.id.user", "user": user }) }

/// An appservice signs in as a user it registered, and as itself.
///
/// A user it has not registered is refused with `M_FORBIDDEN`, which leaves no
/// device, and one outside its namespace with `M_EXCLUSIVE`. Without an
/// appservice's token the sign-in is refused as any request with a bad token is.
#[tracing::instrument(level = "debug", skip_all)]
async fn as_an_appservice(services: &Services, base: &str) -> Result {
	let sign_in = |token, user| {
		let body = json!({
			"type": "m.login.application_service",
			"identifier": identifier(user),
		});

		answer(services, base, "login", token, body)
	};

	let bridge = Some(BRIDGE_TOKEN);
	let bot = UserId::parse_with_server_name("join_bot", services.globals.server_name())?;
	let forbidden = (403, json!("M_FORBIDDEN"));

	assert_eq!(refusal(sign_in(bridge, "join_bot").await?), forbidden, "never registered");

	let devices = services
		.users
		.all_device_ids(&bot)
		.ready_fold(0_usize, |devices, _| devices.saturating_add(1))
		.await;

	assert_eq!(devices, 0, "a refused sign-in left a device");

	let body = json!({ "type": "m.login.application_service", "username": "join_bot" });
	let (status, body) = answer(services, base, "register", bridge, body).await?;

	assert_eq!(status, 200, "{body}");

	for user in ["join_bot", BRIDGE.sender_localpart] {
		let (status, body) = sign_in(bridge, user).await?;

		assert_eq!(status, 200, "{user}: {body}");
	}

	for token in TOKENS {
		let errcode = token.map_or("M_MISSING_TOKEN", |_| "M_UNKNOWN_TOKEN");

		assert_eq!(
			refusal(sign_in(token, "join_bot").await?),
			(401, json!(errcode)),
			"{token:?}"
		);
	}

	for user in ["login_user", "@join_bot:elsewhere.example"] {
		let outside = refusal(sign_in(bridge, user).await?);

		assert_eq!(outside, (400, json!("M_EXCLUSIVE")), "{user}, outside the namespace");
	}

	Ok(())
}

fn refusal((status, body): (u16, Value)) -> (u16, Value) { (status, body["errcode"].clone()) }

#[tracing::instrument(level = "debug", skip_all)]
async fn answer(
	services: &Services,
	base: &str,
	path: &str,
	token: Option<&str>,
	body: Value,
) -> Result<(u16, Value)> {
	let request = services
		.client
		.clients
		.default
		.post(format!("{base}/_matrix/client/v3/{path}"))
		.json(&body);

	let response = token
		.into_iter()
		.fold(request, RequestBuilder::bearer_auth)
		.send()
		.await?;

	let status = response.status().as_u16();

	let body = response.json().await?;

	Ok((status, body))
}
