//! Client-API harness shared by the server-booting tests that opt into it.
//!
//! Each such test is its own binary, so everything here would otherwise be
//! copied once per binary. A binary using only part of the harness expects
//! the dead code on its `mod client;` declaration.

use std::time::Duration;

use reqwest::{Method, Response};
use serde_json::Value;
use tokio::time::{sleep, timeout};
use tuwunel_core::{
	Result, err, implement,
	ruma::{OwnedRoomId, OwnedUserId, UserId},
	utils::BoolExt,
};
use tuwunel_service::{
	Services,
	users::{NewDevice, Register},
};

/// Password of an account `register` makes.
///
/// Most tests never sign in with it, since `register` also installs the device
/// token each request then carries.
pub(crate) const PASSWORD: &str = "tuwunel-test-harness-password";

const POLL_INTERVAL: Duration = Duration::from_millis(20);

const READY_DEADLINE: Duration = Duration::from_secs(10);

/// One user's authenticated view of the client API.
///
/// The running services own the HTTP client requests go out on, the base
/// carries the ephemeral port the test bound, and the token names the user.
pub(crate) struct Client<'a> {
	pub(crate) services: &'a Services,
	pub(crate) base: &'a str,
	pub(crate) token: &'a str,
}

/// Create a room from a `createRoom` body and return its id.
///
/// The body stays the caller's, since what makes a room interesting differs
/// per test; only the request and the id it answers with are shared.
#[implement(Client, params = "<'_>")]
pub(crate) async fn create_room(&self, body: &Value) -> Result<OwnedRoomId> {
	let response = self.post("createRoom", body).await?;

	Ok(field(&response, "room_id")?.try_into()?)
}

/// Post a JSON body to one endpoint path as this user and parse the reply.
///
/// A non-success status is the error, so a caller only ever sees the body of
/// an accepted request.
#[implement(Client, params = "<'_>")]
pub(crate) async fn post(&self, path: &str, body: &Value) -> Result<Value> {
	self.post_json(&self.url(path), body).await
}

/// The v3 client-API URL for one endpoint path.
///
/// Every v3 request in the harness is addressed through here, so that prefix
/// is stated once; other versions name theirs through `client_url`.
#[implement(Client, params = "<'_>")]
pub(crate) fn url(&self, path: &str) -> String { self.client_url("v3/", path) }

/// A URL under the client-API root, from a prefix and what follows it.
///
/// The base and the root are stated here once, for versioned endpoints and
/// unstable ones alike.
#[implement(Client, params = "<'_>")]
pub(crate) fn client_url(&self, prefix: &str, rest: &str) -> String {
	format!("{}/_matrix/client/{prefix}{rest}", self.base)
}

/// Post a JSON body to an absolute URL as this user and parse the reply.
///
/// Where `post` takes a v3 endpoint path, this takes any URL; a
/// non-success status is the error.
#[implement(Client, params = "<'_>")]
pub(crate) async fn post_json(&self, url: &str, body: &Value) -> Result<Value> {
	let response = self.post_url(url, body).await?;

	accepted(response).await
}

/// Post a JSON body to an absolute URL as this user and keep the raw reply.
///
/// The status stays the caller's to judge, so a test can assert a refusal as
/// readily as a success, on any API the server hosts.
#[implement(Client, params = "<'_>")]
pub(crate) async fn post_url(&self, url: &str, body: &Value) -> Result<Response> {
	self.request(Method::POST, url, body).await
}

/// Send a JSON body to an absolute URL with any method as this user and keep
/// the raw reply.
///
/// The status stays the caller's to judge, and every method carries the same
/// bearer token and JSON body encoding.
#[implement(Client, params = "<'_>")]
pub(crate) async fn request(&self, method: Method, url: &str, body: &Value) -> Result<Response> {
	let response = self
		.services
		.client
		.clients
		.default
		.request(method, url)
		.bearer_auth(self.token)
		.json(body)
		.send()
		.await?;

	Ok(response)
}

/// Parse the JSON body of a reply the server accepted.
///
/// A non-success status is the error, so a caller only ever sees the body of
/// an accepted request.
pub(crate) async fn accepted(response: Response) -> Result<Value> {
	let body = response.error_for_status()?.json().await?;

	Ok(body)
}

/// Wait for the listener to answer, which the boot does not itself await.
///
/// A request issued before then fails to connect, so the probe retries until
/// the versions endpoint answers or the deadline passes.
pub(crate) async fn wait_until_ready(services: &Services, base: &str) -> Result {
	let url = format!("{base}/_matrix/client/versions");

	let ready = poll_until(READY_DEADLINE, async || {
		services
			.client
			.clients
			.default
			.get(&url)
			.send()
			.await
			.is_ok()
	})
	.await;

	ready
		.into_option()
		.ok_or_else(|| err!("server listener did not become ready"))
}

/// Whether the condition holds before the deadline.
///
/// A server-side effect trails the response that triggers it, so neither
/// outcome reads off a single sample: a positive case needs the poll, and a
/// negative case is only proven by the whole deadline elapsing.
// AsyncFn cannot express a Send bound on its call future without an unstable
// associated type, and every caller drives this on one runtime thread.
#[expect(clippy::future_not_send)]
pub(crate) async fn poll_until<Condition>(deadline: Duration, condition: Condition) -> bool
where
	Condition: AsyncFn() -> bool,
{
	timeout(deadline, async {
		while !condition().await {
			sleep(POLL_INTERVAL).await;
		}
	})
	.await
	.is_ok()
}

/// Register a local user and give it a device holding `token`.
///
/// The device is created directly rather than through the client API so the
/// token is known up front and every later request can carry it.
pub(crate) async fn register(
	services: &Services,
	localpart: &str,
	token: &str,
) -> Result<OwnedUserId> {
	let user_id = register_account(services, localpart, PASSWORD).await?;

	let new_device = NewDevice {
		access_token: Some(token),
		..Default::default()
	};

	services
		.users
		.create_device(&user_id, new_device)
		.await?;

	Ok(user_id)
}

/// Register a local user with a password and no device.
///
/// It suits a test that signs in itself or gives the user a device of its own.
pub(crate) async fn register_account(
	services: &Services,
	localpart: &str,
	password: &str,
) -> Result<OwnedUserId> {
	let user_id = UserId::parse_with_server_name(localpart, services.globals.server_name())?;

	services
		.users
		.full_register(Register {
			user_id: Some(&user_id),
			password: Some(password),
			..Default::default()
		})
		.await?;

	Ok(user_id)
}

/// Read a required string field out of a response body.
///
/// A response missing the field is a test failure rather than a case to
/// handle, so the error names it and the caller propagates.
pub(crate) fn field<'a>(response: &'a Value, name: &str) -> Result<&'a str> {
	response
		.get(name)
		.and_then(Value::as_str)
		.ok_or_else(|| err!("response omitted {name}"))
}
