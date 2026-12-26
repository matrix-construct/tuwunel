//! A bound email address signs in, and confirms a password, as its account.
//!
//! `/login` and the password stage of interactive authentication look it up the
//! same way.

#![cfg(test)]

use std::{
	iter::{once, repeat_n},
	net::{IpAddr, Ipv4Addr},
};

use futures::{StreamExt, TryStreamExt, future::join_all};
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use tuwunel_core::{
	Result,
	itertools::Itertools,
	ruma::{MilliSecondsSinceUnixEpoch, OwnedUserId, UserId, thirdparty::Medium},
	utils::IterStream,
};
use tuwunel_service::{Services, users::NewDevice};

use self::{
	fixture::boot,
	login::{expect_error, expect_signed_in, login, post, send},
};

#[expect(
	dead_code,
	reason = "Only listener readiness is shared with the client API harness."
)]
mod client;
mod fixture;
#[expect(
	dead_code,
	reason = "Only the helpers that take a whole body are used."
)]
#[path = "fixture/login.rs"]
mod login;

/// A sign-in's status, errcode and message.
///
/// A client can tell two refusals apart by any of them.
type Answer = (StatusCode, Value, Value);

const PASSWORD: &str = "email-login-password";
const BURST: usize = 3;
const OPTIONS: [&str; 6] = [
	"logging.global_default=false",
	"rate_limiting.login.account.burst_count=1000",
	"rate_limiting.login.failed.burst_count=3",
	"rate_limiting.login.failed.per_second=0.000001",
	"authentication.argon2.m_cost=64",
	"authentication.argon2.t_cost=1",
];

/// A bound address stands for its account, and any other name for none.
///
/// An address that names nobody is refused as an unknown user ID is, and counts
/// against the same limits, so the answers do not tell which addresses are bound.
#[test]
fn bound_email_address_signs_in() -> Result {
	boot("login-email", OPTIONS, async |services, base| {
		let owner = account(services, "owner", "strauss@example.test").await?;

		account(services, "other", "other@example.test").await?;
		signs_in(services, base, &owner).await?;
		refusals_read_alike(services, base).await?;
		limit_is_the_accounts(base, &owner).await?;
		confirms_a_password(services, base, &owner).await
	})
}

#[tracing::instrument(level = "debug", skip_all)]
async fn signs_in(services: &Services, base: &str, owner: &UserId) -> Result {
	let spelled = |address| password(&email(address), PASSWORD);
	let legacy = json!({
		"type": "m.login.password",
		"medium": "email",
		"address": "strauss@example.test",
		"password": PASSWORD,
	});

	let beside = |identifier: Value, user: &str| {
		json!({
			"type": "m.login.password",
			"identifier": identifier,
			"user": user,
			"password": PASSWORD,
		})
	};

	let phone = json!({"type": "m.id.phone", "country": "GB", "phone": "07700900000"});

	for body in [
		spelled("strauss@example.test"),
		spelled("STRAUSS@Example.Test"),
		spelled("Strauß@example.test"),
		legacy,
		beside(email("strauss@example.test"), "other"),
		beside(phone, "owner"),
	] {
		let (status, answer) = login(services, base, &body).await?;

		expect_signed_in(&body, status, &answer)?;
		assert_eq!(answer["user_id"], owner.as_str(), "{body}");
	}

	let medium = "org.example";
	let address = "strauss@example.test";
	let elsewhere = json!({"type": "m.id.thirdparty", "medium": medium, "address": address});
	let (status, answer) = login(services, base, &password(&elsewhere, PASSWORD)).await?;

	expect_error(
		"a bound address under another medium",
		status,
		&answer,
		StatusCode::FORBIDDEN,
		"M_FORBIDDEN",
	)?;

	// The address outranks the older field, even one that names nobody.
	let malformed = beside(email("not an address"), "owner");
	let (status, answer) = login(services, base, &malformed).await?;

	expect_error(
		"a malformed address beside a user name",
		status,
		&answer,
		StatusCode::FORBIDDEN,
		"M_FORBIDDEN",
	)?;

	let unknown_type = password(&json!({"type": "org.example.badge", "badge": "7"}), PASSWORD);
	let (status, answer) = login(services, base, &unknown_type).await?;

	expect_error(
		"an unknown identifier type",
		status,
		&answer,
		StatusCode::BAD_REQUEST,
		"M_UNKNOWN",
	)
}

/// Every name that leads to no sign-in gets the answers an unknown user ID gets.
///
/// Each is tried from an address of its own, up to the refusal past the burst.
#[tracing::instrument(level = "debug", skip_all)]
async fn refusals_read_alike(services: &Services, base: &str) -> Result {
	let gone = account(services, "gone", "gone@example.test").await?;

	services.users.set_password(&gone, None).await?;
	bind(services, &gone, "gone@example.test").await?;

	let long = format!("{}@example.test", "a".repeat(600));
	let number =
		json!({"type": "m.id.thirdparty", "medium": "msisdn", "address": "447700900000"});

	let phone = json!({"type": "m.id.phone", "country": "GB", "phone": "07700900000"});
	let medium = json!({"type": "m.id.thirdparty", "medium": "org.example", "address": "7"});
	let names = [
		json!({"type": "m.id.user", "user": "nobody"}),
		email("nobody@example.test"),
		email("gone@example.test"),
		email("not an address"),
		email("@example.test"),
		email(&long),
		number,
		phone,
		medium,
	];

	let requests = names
		.iter()
		.zip(16..)
		.map(|(name, host)| attempts(base, host, name));

	let answers: Vec<_> = join_all(requests)
		.await
		.into_iter()
		.try_collect()?;

	let error =
		|errcode: &str, message: &str| (json!(errcode), json!(format!("{errcode}: {message}")));

	let (code, message) = error("M_FORBIDDEN", "Invalid username or password.");
	let refused = (StatusCode::FORBIDDEN, code, message);
	let (code, message) = error("M_LIMIT_EXCEEDED", "Too many password authentication attempts.");

	let limited = (StatusCode::TOO_MANY_REQUESTS, code, message);
	let expected: Vec<_> = repeat_n(refused, BURST)
		.chain(once(limited))
		.collect();

	names
		.iter()
		.zip(&answers)
		.for_each(|(name, answers)| assert_eq!(answers, &expected, "{name}"));

	Ok(())
}

/// An address gives no allowance beside its account's own.
///
/// Once guesses by the address have used it up, the right password is refused
/// under the user ID too.
#[tracing::instrument(level = "debug", skip_all)]
async fn limit_is_the_accounts(base: &str, owner: &UserId) -> Result {
	let host = 40;
	let client = loopback(host)?;
	let user = json!({"type": "m.id.user", "user": owner});

	attempts(base, host, &email("strauss@example.test")).await?;

	let request = client
		.post(format!("{base}/_matrix/client/v3/login"))
		.json(&password(&user, PASSWORD));

	let (status, answer) = send(request).await?;

	expect_error(
		"the account past its address's burst",
		status,
		&answer,
		StatusCode::TOO_MANY_REQUESTS,
		"M_LIMIT_EXCEEDED",
	)
}

/// The password stage takes the account's own address and no other.
///
/// An address that is bound elsewhere and one bound nowhere get one refusal,
/// which takes no attempt from the account.
#[tracing::instrument(level = "debug", skip_all)]
async fn confirms_a_password(services: &Services, base: &str, owner: &UserId) -> Result {
	let token = "login-email-access-token-of-the-owner";
	let new_device = NewDevice {
		access_token: Some(token),
		..Default::default()
	};

	services
		.users
		.create_device(owner, new_device)
		.await?;

	let remove = async |name: &Value| {
		let auth = password(name, PASSWORD);
		let body = json!({"devices": [], "auth": auth});

		send(post(services, base, "delete_devices", &body).bearer_auth(token)).await
	};

	let medium = json!({
		"type": "m.id.thirdparty",
		"medium": "org.example",
		"address": "strauss@example.test",
	});

	for name in [email("other@example.test"), email("nobody@example.test"), medium] {
		for _ in 0..=BURST {
			let (status, answer) = remove(&name).await?;

			expect_error(&name, status, &answer, StatusCode::FORBIDDEN, "M_FORBIDDEN")?;
			assert_eq!(
				answer["error"], "M_FORBIDDEN: User ID and access token mismatch.",
				"{name}"
			);
		}
	}

	let (status, answer) = remove(&email("STRAUSS@example.test")).await?;

	assert_eq!(status, StatusCode::OK, "{answer}");

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn attempts(base: &str, host: u8, name: &Value) -> Result<Vec<Answer>> {
	let client = loopback(host)?;
	let body = password(name, "a-wrong-password");
	let url = format!("{base}/_matrix/client/v3/login");

	let tries = 0..=BURST;

	tries
		.stream()
		.then(async |_| send(client.post(&url).json(&body)).await)
		.map_ok(|(status, body)| (status, body["errcode"].clone(), body["error"].clone()))
		.try_collect()
		.await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn account(services: &Services, localpart: &str, address: &str) -> Result<OwnedUserId> {
	let user_id = UserId::parse_with_server_name(localpart, services.globals.server_name())?;

	services
		.users
		.create(&user_id, Some(PASSWORD), None)
		.await?;

	bind(services, &user_id, address).await?;

	Ok(user_id)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn bind(services: &Services, user_id: &UserId, address: &str) -> Result {
	let now = MilliSecondsSinceUnixEpoch::now();

	services
		.threepid
		.put_binding(user_id, address, Medium::Email, now, now)
		.await;

	Ok(())
}

fn loopback(host: u8) -> Result<Client> {
	let address = IpAddr::V4(Ipv4Addr::new(127, 0, 0, host));
	let client = Client::builder()
		.no_proxy()
		.local_address(address)
		.build()?;

	Ok(client)
}

fn email(address: &str) -> Value {
	json!({"type": "m.id.thirdparty", "medium": "email", "address": address})
}

fn password(identifier: &Value, password: &str) -> Value {
	json!({"type": "m.login.password", "identifier": identifier, "password": password})
}
