//! Antispam receivers are asked before a login issues an access token.
//!
//! One receiver `l` enables `check_login_for_spam`, failing closed. Each case
//! logs in through `/login` or the OIDC token endpoint, checks the request `l`
//! saw, then the client's answer. A refused login writes no device, and an
//! admin's login is never asked about.

#![cfg(test)]
#![cfg(feature = "oidc")]

use std::{net::TcpListener, pin::pin, time::SystemTime};

use futures::{
	StreamExt,
	future::{Either, select},
};
use reqwest::{
	Client, Method, RequestBuilder, Response, StatusCode,
	header::{HeaderValue, USER_AGENT},
};
use serde_json::{Value, from_str, from_value, json};
use tuwunel_core::{
	Err, Result, implement,
	ruma::{OwnedDeviceId, OwnedUserId, UserId},
	utils::random_string,
};
use tuwunel_service::{
	Services,
	oauth::server::AuthRequest,
	users::{LoginTokenPurpose, Register},
};

use self::{
	answered::answered,
	appservice::{Bridge, register_appservice},
	client::field,
	fixture::boot,
	receiver::{Answer, Receivers, serve},
	refused::refused,
};

mod appservice;
#[expect(dead_code)] // The receiver stub polls through the harness; nothing else is used.
mod client;
mod fixture;

#[path = "client/answered.rs"]
mod answered;
#[expect(dead_code)] // Redirects, parked answers and the arrival order are not driven here.
#[path = "antispam/receiver.rs"]
mod receiver;
#[path = "client/refused.rs"]
mod refused;

const FORBIDDEN: StatusCode = StatusCode::FORBIDDEN;

const DENIED: &str = "No logins";

const PASSWORD: &str = "antispam-login-password";

const REDIRECT: &str = "https://client.example/callback";

const BRIDGE: Bridge<'static> = Bridge {
	id: "antispam-login",
	token: "antispam-login-bridge-token",
	sender_localpart: "login_bridge",
	users: Some("^@login_bridge.*$"),
	aliases: None,
};

struct Harness<'a> {
	services: &'a Services,
	base: &'a str,
	receivers: &'a Receivers,
	http: Client,
	bob_id: OwnedUserId,
	carol_id: OwnedUserId,
}

#[derive(Clone, Copy, Default)]
struct Device<'a> {
	id: Option<&'a str>,
	name: Option<&'a str>,
	agent: Option<&'a [u8]>,
}

#[test]
fn receivers_are_asked_before_a_login_issues_a_token() -> Result {
	let listener = TcpListener::bind(("127.0.0.1", 0))?;
	let stub = format!("http://{}", listener.local_addr()?);
	let options = [
		format!("antispam.l.base_url=\"{stub}/l\""),
		"antispam.l.authorization=\"l-secret\"".to_owned(),
		"antispam.l.enabled_callbacks=[\"check_login_for_spam\"]".to_owned(),
		"antispam.l.fail_open={ check_login_for_spam = false }".to_owned(),
		"admin.room.create=true".to_owned(),
		"registration.grant_admin_to_first_user=false".to_owned(),
		"well_known.client=\"https://localhost\"".to_owned(),
		"authentication.oidc.native_auth=true".to_owned(),
		"authentication.oidc.require_pkce=false".to_owned(),
		"rate_limiting.login.account.burst_count=1000".to_owned(),
		"rate_limiting.login.address.burst_count=1000".to_owned(),
	];

	boot(
		"antispam_login",
		options.iter().map(String::as_str),
		async |services: &Services, base: &str| exercise(services, base, listener).await,
	)
}

async fn exercise(services: &Services, base: &str, listener: TcpListener) -> Result {
	let (receivers, _stub) = serve(services, listener).await?;
	let bob_id = account(services, "bob").await?;
	let carol_id = account(services, "carol").await?;
	let admin_id = account(services, "admin").await?;

	// The grant builds the admin room directly, so nothing is asked.
	services.admin.make_user_admin(&admin_id).await?;
	register_appservice(services, &BRIDGE).await?;
	receivers.quiet()?;

	let h = Harness {
		services,
		base,
		receivers: &receivers,
		http: Client::builder().no_proxy().build()?,
		bob_id,
		carol_id,
	};

	h.passwords().await?;
	h.refusals().await?;
	h.tokens().await?;
	h.bridge().await?;
	h.grants().await?;
	h.deactivation().await?;
	h.exemption().await?;

	receivers.quiet()
}

/// Password logins send the client's device fields to `l`, with missing
/// values represented as `null`.
///
/// An unreadable user agent becomes `null` without preventing login.
#[implement(Harness, params = "<'_>")]
async fn passwords(&self) -> Result {
	let named = Device {
		id: Some("DEV1"),
		name: Some("Phone"),
		agent: Some(b"test-agent/1".as_slice()),
	};

	let unreadable = Device {
		agent: Some(b"agent\xff".as_slice()),
		..Device::default()
	};

	self.admitted(named, Some("test-agent/1")).await?;
	self.admitted(Device::default(), None).await?;
	self.admitted(unreadable, None).await?;
	self.receivers.quiet()
}

/// A deny refuses the login with the receiver's text.
///
/// A fault refuses it with the unavailable text, and neither writes the
/// device.
#[implement(Harness, params = "<'_>")]
async fn refusals(&self) -> Result {
	let refusals = [
		(deny(DENIED), "M_FORBIDDEN", format!("M_FORBIDDEN: {DENIED}")),
		(
			Answer::Json(StatusCode::INTERNAL_SERVER_ERROR, json!({})),
			"M_UNKNOWN",
			"M_UNKNOWN: The server's antispam service is unavailable.".to_owned(),
		),
	];

	let device = Device { id: Some("REFUSED"), ..Device::default() };

	for (answer, errcode, text) in refusals {
		let devices = self.devices(&self.bob_id).await;

		self.receivers.script("l", answer);

		let response = self.password(device).await?;

		self.asked(login_body(&self.bob_id, device, None, None))
			.await?;

		let body = refused(response, FORBIDDEN, errcode).await?;

		assert_eq!(body["error"], text);
		assert!(
			!self.has_device(&self.bob_id, "REFUSED").await?,
			"a refused login wrote its device"
		);

		assert_eq!(
			self.devices(&self.bob_id).await,
			devices,
			"a refused login changed the devices"
		);
	}

	self.receivers.quiet()
}

/// A login token asks `l` with the provider that authenticated its owner.
///
/// One from `/login/get_token` carries none, and getting it asks nothing.
#[implement(Harness, params = "<'_>")]
async fn tokens(&self) -> Result {
	let token = random_string(32);
	let _expires_in = self
		.services
		.users
		.create_login_token_with_provider(
			&self.bob_id,
			&token,
			Some("idp-x"),
			LoginTokenPurpose::Login,
		);

	self.token_login(&token, Some("idp-x")).await?;

	let response = self.password(Device::default()).await?;

	self.asked(login_body(&self.bob_id, Device::default(), None, None))
		.await?;

	let session = answered_json(response, StatusCode::OK).await?;
	let auth = json!({ "auth": password_login("bob", Device::default()) });
	let response = self
		.http
		.post(format!("{}/_matrix/client/v1/login/get_token", self.base))
		.bearer_auth(field(&session, "access_token")?)
		.json(&auth)
		.send()
		.await?;

	let minted = answered_json(response, StatusCode::OK).await?;

	self.receivers.quiet()?;
	self.token_login(field(&minted, "login_token")?, None)
		.await?;

	self.receivers.quiet()
}

/// An appservice's login of its own user is asked about too.
///
/// Only admins are exempt; an appservice is not.
#[implement(Harness, params = "<'_>")]
async fn bridge(&self) -> Result {
	let user_id = UserId::parse_with_server_name(
		BRIDGE.sender_localpart,
		self.services.globals.server_name(),
	)?;

	let body = json!({
		"type": "m.login.application_service",
		"identifier": { "type": "m.id.user", "user": BRIDGE.sender_localpart },
	});

	let response = self
		.login_as(&body, None)
		.bearer_auth(BRIDGE.token)
		.send()
		.await?;

	self.admits(response, login_body(&user_id, Device::default(), None, None))
		.await?;

	self.receivers.quiet()
}

/// An OIDC grant asks `l` with the scope's device, the client's name and the
/// provider; a refusal is `invalid_grant` with the text, and no device.
///
/// A native grant's empty provider is sent as `null`.
#[implement(Harness, params = "<'_>")]
async fn grants(&self) -> Result {
	let registration = json!({ "redirect_uris": [REDIRECT], "client_name": "Phone app" });
	let client_id = self
		.services
		.oauth
		.get_server()?
		.register_client(from_value(registration)?)
		.await?
		.client_id;

	let device = |id| Device {
		id: Some(id),
		name: Some("Phone app"),
		agent: None,
	};

	let agent = Some("oidc-agent/1");
	let response = self
		.grant(&client_id, "OIDC1", Some("idp-y"))
		.await?;

	self.asked(login_body(&self.bob_id, device("OIDC1"), agent, Some("idp-y")))
		.await?;

	let body = answered_json(response, StatusCode::OK).await?;

	assert!(body["access_token"].is_string(), "{body}");

	let devices = self.devices(&self.bob_id).await;

	self.receivers.script("l", deny(DENIED));

	let response = self.grant(&client_id, "OIDC2", Some("")).await?;

	self.asked(login_body(&self.bob_id, device("OIDC2"), agent, None))
		.await?;

	let body = answered_json(response, StatusCode::BAD_REQUEST).await?;

	assert_eq!(body["error"], "invalid_grant", "{body}");
	assert_eq!(body["error_description"], format!("M_FORBIDDEN: {DENIED}"));
	assert!(
		!self.has_device(&self.bob_id, "OIDC2").await?,
		"a refused grant wrote its device"
	);

	assert_eq!(self.devices(&self.bob_id).await, devices, "a refused grant changed the devices");
	self.receivers.quiet()
}

/// The server issues no token when the account is deactivated while `l`
/// considers the login.
///
/// The account is checked again once `l` allows the login, so the login is
/// refused as deactivated and writes no device.
#[implement(Harness, params = "<'_>")]
async fn deactivation(&self) -> Result {
	let Self { receivers, carol_id, .. } = self;
	let device = Device { id: Some("HELD"), ..Device::default() };
	let body = password_login("carol", device);

	receivers.script("l", Answer::Park);

	let login = pin!(self.login(&body, None));
	let login = match select(login, pin!(receivers.arrived.notified())).await {
		| Either::Left((done, _)) => return Err!("the ask was not held: {done:?}"),
		| Either::Right(((), login)) => login,
	};

	self.services
		.users
		.deactivate_account(carol_id)
		.await?;

	receivers.release.notify_one();

	let response = login.await?;

	self.asked(login_body(carol_id, device, None, None))
		.await?;

	refused(response, FORBIDDEN, "M_USER_DEACTIVATED").await?;
	assert!(
		!self.has_device(carol_id, "HELD").await?,
		"a deactivated account's login wrote its device"
	);

	receivers.quiet()
}

/// An admin's login is never asked about.
///
/// The next request `l` sees is Bob's, so no ask of the admin's was recorded.
#[implement(Harness, params = "<'_>")]
async fn exemption(&self) -> Result {
	let body = password_login("admin", Device::default());
	let response = self.login(&body, None).await?;

	answered(response, StatusCode::OK).await?;
	self.admitted(Device::default(), None).await?;
	self.receivers.quiet()
}

/// Logs Bob in by password, checks the ask `l` saw and the login's 200.
///
/// `agent` is the user agent the server reads, never the bytes sent.
#[implement(Harness, params = "<'_>")]
async fn admitted(&self, device: Device<'_>, agent: Option<&str>) -> Result {
	let response = self.password(device).await?;

	self.admits(response, login_body(&self.bob_id, device, agent, None))
		.await
}

/// Checks the ask `l` saw for a login, then the login's 200.
///
/// The ask is checked first, so a login refused before asking fails as unasked
/// rather than on its status.
#[implement(Harness, params = "<'_>")]
async fn admits(&self, response: Response, expected: Value) -> Result {
	self.asked(expected).await?;
	answered(response, StatusCode::OK).await?;

	Ok(())
}

/// Mints an authorization code for Bob and exchanges it at the token
/// endpoint.
///
/// The code's scope names the device, and the request carries a user agent.
#[implement(Harness, params = "<'_>")]
async fn grant(&self, client_id: &str, device: &str, provider: Option<&str>) -> Result<Response> {
	let now = SystemTime::now();
	let request = AuthRequest {
		client_id: client_id.to_owned(),
		redirect_uri: REDIRECT.to_owned(),
		scope: format!("openid urn:matrix:client:device:{device}"),
		state: None,
		nonce: None,
		code_challenge: None,
		code_challenge_method: None,
		idp_id: provider.map(ToOwned::to_owned),
		local_auth_selected: false,
		response_mode: None,
		created_at: now,
		expires_at: now,
	};

	let code = self
		.services
		.oauth
		.get_server()?
		.create_auth_code(&request, self.bob_id.clone());

	let fields = [
		("grant_type", "authorization_code"),
		("client_id", client_id),
		("redirect_uri", REDIRECT),
		("code", &code),
	];

	let response = self
		.http
		.post(format!("{}/_tuwunel/oidc/token", self.base))
		.header(USER_AGENT, "oidc-agent/1")
		.form(&fields)
		.send()
		.await?;

	Ok(response)
}

/// Logs Bob in with the token, which `l` sees with `provider`.
///
/// The login sends no device fields and no user agent, so only the provider
/// sets this ask apart.
#[implement(Harness, params = "<'_>")]
async fn token_login(&self, token: &str, provider: Option<&str>) -> Result {
	let body = json!({ "type": "m.login.token", "token": token });
	let response = self.login(&body, None).await?;

	self.admits(response, login_body(&self.bob_id, Device::default(), None, provider))
		.await
}

#[implement(Harness, params = "<'_>")]
async fn password(&self, device: Device<'_>) -> Result<Response> {
	let body = password_login("bob", device);

	self.login(&body, device.agent).await
}

#[implement(Harness, params = "<'_>")]
async fn login(&self, body: &Value, agent: Option<&[u8]>) -> Result<Response> {
	let response = self.login_as(body, agent).send().await?;

	Ok(response)
}

/// A `/login` request carrying the user agent's bytes as they are.
///
/// Any bytes a header value may hold are sent, including ones that are not
/// UTF-8, so a case can send one the `User-Agent` grammar refuses.
#[implement(Harness, params = "<'_>")]
fn login_as(&self, body: &Value, agent: Option<&[u8]>) -> RequestBuilder {
	let request = self
		.http
		.post(format!("{}/_matrix/client/v3/login", self.base))
		.json(body);

	let agent = agent.map(|agent| HeaderValue::from_bytes(agent).expect("a header's bytes"));

	match agent {
		| None => request,
		| Some(agent) => request.header(USER_AGENT, agent),
	}
}

/// Checks `l`'s oldest unchecked request.
///
/// Its method, path, credential, content type and whole body must all match.
#[implement(Harness, params = "<'_>")]
async fn asked(&self, expected: Value) -> Result {
	let asked = self.receivers.next("l").await?;

	assert_eq!(asked.method, Method::POST, "{}", asked.path);
	assert_eq!(asked.path, "/l/check_login_for_spam");
	assert_eq!(asked.authorization.as_deref(), Some("Bearer l-secret"), "{}", asked.path);
	assert_eq!(asked.content_type.as_deref(), Some("application/json"), "{}", asked.path);
	assert_eq!(asked.body, expected, "{}", asked.path);

	Ok(())
}

#[implement(Harness, params = "<'_>")]
async fn devices(&self, user_id: &UserId) -> Vec<OwnedDeviceId> {
	self.services
		.users
		.all_device_ids(user_id)
		.map(ToOwned::to_owned)
		.collect()
		.await
}

#[implement(Harness, params = "<'_>")]
async fn has_device(&self, user_id: &UserId, device: &str) -> Result<bool> {
	self.services
		.users
		.try_device_exists(user_id, device.into())
		.await
}

async fn account(services: &Services, localpart: &str) -> Result<OwnedUserId> {
	let user_id = UserId::parse_with_server_name(localpart, services.globals.server_name())?;

	services
		.users
		.full_register(Register {
			user_id: Some(&user_id),
			password: Some(PASSWORD),
			..Default::default()
		})
		.await?;

	Ok(user_id)
}

/// A password login's body, with the device's id and name.
///
/// An absent id or name is sent as `null`, which the server reads as absent.
fn password_login(localpart: &str, device: Device<'_>) -> Value {
	json!({
		"type": "m.login.password",
		"identifier": { "type": "m.id.user", "user": localpart },
		"password": PASSWORD,
		"device_id": device.id,
		"initial_device_display_name": device.name,
	})
}

/// The body `l` is asked with for a login.
///
/// The device's agent bytes are not read: `agent` is the user agent the server
/// reads from them, and the address is always the loopback the test sends from.
fn login_body(
	user_id: &UserId,
	device: Device<'_>,
	agent: Option<&str>,
	provider: Option<&str>,
) -> Value {
	json!({
		"user_id": user_id,
		"device_id": device.id,
		"initial_display_name": device.name,
		"request_info": [[agent, "127.0.0.1"]],
		"auth_provider_id": provider,
	})
}

/// Checks a response's status and reads its JSON body.
async fn answered_json(response: Response, status: StatusCode) -> Result<Value> {
	let text = answered(response, status).await?;

	Ok(from_str(&text)?)
}

fn deny(text: &str) -> Answer {
	Answer::Json(FORBIDDEN, json!({ "errcode": "M_FORBIDDEN", "error": text }))
}
