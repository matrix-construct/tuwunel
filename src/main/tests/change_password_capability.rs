#![cfg(test)]

#[path = "change_password_capability/accounts.rs"]
mod accounts;
mod appservice;

#[path = "client/answered.rs"]
mod answered;

#[expect(
	dead_code,
	reason = "Only the raw requests and the readiness probe are used."
)]
mod client;

#[path = "fixture/config.rs"]
mod config;
mod fixture;
#[path = "fixture/restore.rs"]
mod restore;

#[cfg(feature = "jwt_login")]
mod jwt;

#[path = "client/refused.rs"]
mod refused;

use reqwest::{Method, Response, StatusCode};
use serde_json::{Value, json};
use tuwunel_core::{Config, Result, err, ruma::api::error::ErrorKind};
use tuwunel_service::Services;

#[cfg(feature = "jwt_login")]
use self::jwt::mint;
use self::{
	accounts::{ACCOUNTS, create_all, token, user_id},
	answered::answered,
	appservice::{Bridge, register_appservice},
	client::{Client, PASSWORD, accepted},
	config::amend,
	fixture::boot,
	refused::refused,
	restore::restore,
};

#[derive(Clone, Copy)]
struct Site<'a> {
	services: &'a Services,
	base: &'a str,
}

const BRIDGE: Bridge<'static> = Bridge {
	id: "change-password",
	token: "change-password-capability-bridge-access-token",
	sender_localpart: "password_bridge",
	users: Some("^@local:.*$"),
	aliases: None,
};

const NEW_PASSWORD: &str = "change-password-capability-new-password";
const SECRET: &str = "change-password-capability-secret";

/// The capability tells each account whether it can change its password.
///
/// Every answer is held against what the endpoint does with the account's
/// request, with JWT sign-in off and on, and with password login off.
#[test]
fn change_password_capability() -> Result {
	let secret = format!("jwt.key=\"{SECRET}\"");
	let options = [
		"logging.enable=false",
		"jwt.enable=false",
		"jwt.format=\"HMAC\"",
		"jwt.algorithm=\"HS256\"",
		secret.as_str(),
		"identity_provider.test.client_id=\"change-password-idp\"",
		"identity_provider.test.client_secret=\"test-secret\"",
		"identity_provider.test.brand=\"test\"",
		"identity_provider.test.issuer_url=\"https://idp.invalid\"",
		"identity_provider.test.discovery=false",
	];

	boot("change-password-capability", options, async |services, base| {
		let site = Site { services, base };

		create_all(services).await?;
		follows_the_stages(site).await?;
		no_provider_left(site).await?;
		provider_replaced(site).await?;
		bridge_is_told_no(site).await?;
		changes_with_the_old_password(site).await?;

		#[cfg(feature = "jwt_login")]
		follows_the_origin(site).await?;

		password_login_off(site).await
	})
}

/// Without JWT sign-in, the account needs a password or a linked provider.
///
/// This holds each answer against the flows the endpoint offers.
#[tracing::instrument(level = "debug", skip_all)]
async fn follows_the_stages(site: Site<'_>) -> Result {
	for (name, _, _, stage, refusal) in ACCOUNTS {
		let offered = challenge(site, name).await?;
		let flows: Vec<_> = stage
			.iter()
			.map(|stage| json!({ "stages": [stage] }))
			.collect();

		assert_eq!(offered["flows"], json!(flows), "{name}: {offered}");

		let enabled = stage.is_some() && refusal.is_none();

		assert_eq!(told(site, &token(name), "").await?, enabled, "{name}");
	}

	Ok(())
}

/// A single sign-on account cannot confirm itself once its provider is gone.
///
/// Its kind alone would still allow the change.
#[tracing::instrument(level = "debug", skip_all)]
async fn no_provider_left(site: Site<'_>) -> Result {
	let original = amend(site.services, without_providers)?;
	let offered = challenge(site, "sso").await?;

	assert_eq!(offered["flows"], json!([]), "{offered}");
	assert!(!told(site, &token("sso"), "").await?, "no provider is left");

	restore(site.services, &original)
}

/// A device whose own provider is gone is offered the only one left.
///
/// With none left, the device has no way to confirm.
#[tracing::instrument(level = "debug", skip_all)]
async fn provider_replaced(site: Site<'_>) -> Result {
	let users = &site.services.users;
	let (user_id, device_id, _) = users.find_from_token(&token("sso")).await?;

	users.mark_oidc_device(&user_id, &device_id, "retired-idp");

	let offered = challenge(site, "sso").await?;
	let provider = &offered["params"]["m.login.sso"]["identity_providers"][0]["id"];

	assert_eq!(provider, "change-password-idp", "{offered}");
	assert!(told(site, &token("sso"), "").await?, "one provider is left");

	no_provider_left(site).await
}

/// An appservice cannot change the password of the user it acts as.
///
/// The user has a password and a device, so only the caller stands in the way.
#[tracing::instrument(level = "debug", skip_all)]
async fn bridge_is_told_no(site: Site<'_>) -> Result {
	register_appservice(site.services, &BRIDGE).await?;

	let (user_id, device_id, _) = site
		.services
		.users
		.find_from_token(&token("local"))
		.await?;

	let query = format!("?user_id={user_id}&device_id={device_id}");

	assert!(!told(site, BRIDGE.token, &query).await?, "the appservice was told it can");

	let body = json!({ "new_password": NEW_PASSWORD });
	let reply = client(site, BRIDGE.token)
		.request(Method::POST, &format!("{}{query}", password_url(site)), &body)
		.await?;

	refused(reply, StatusCode::UNAUTHORIZED, "M_MISSING_TOKEN")
		.await
		.map(drop)
}

/// The change goes through with the old password alone.
///
/// Suspension does not close the endpoint, so the capability stays true.
#[tracing::instrument(level = "debug", skip_all)]
async fn changes_with_the_old_password(site: Site<'_>) -> Result {
	for name in ["local", "suspended"] {
		let offered = challenge(site, name).await?;
		let auth = json!({
			"type": "m.login.password",
			"identifier": { "type": "m.id.user", "user": name },
			"password": PASSWORD,
			"session": offered["session"],
		});

		let reply = change(site, name, Some(auth)).await?;

		answered(reply, StatusCode::OK).await?;
	}

	Ok(())
}

/// With JWT sign-in every account can confirm itself, so its kind decides.
///
/// This leaves the origin and the empty password as the only grounds to refuse.
#[cfg(feature = "jwt_login")]
#[tracing::instrument(level = "debug", skip_all)]
async fn follows_the_origin(site: Site<'_>) -> Result {
	amend(site.services, set_jwt::<true>)?;

	for (name, .., refusal) in ACCOUNTS {
		assert_eq!(told(site, &token(name), "").await?, refusal.is_none(), "{name}");

		let proof = proof(site.services, name)?;
		let auth = json!({ "type": "org.matrix.login.jwt", "token": proof });
		let reply = change(site, name, Some(auth)).await?;

		if let Some((status, errcode)) = refusal {
			refused(reply, status, errcode).await?;
		} else {
			answered(reply, StatusCode::OK).await?;
		}
	}

	amend(site.services, set_jwt::<false>).map(drop)
}

/// No account can change its password while password login is off.
///
/// The refusal comes before the request to authenticate, signed in or out. An
/// administrator's reset does not go through the endpoint and still works, for
/// the accounts it worked for.
#[tracing::instrument(level = "debug", skip_all)]
async fn password_login_off(site: Site<'_>) -> Result {
	let users = &site.services.users;
	let local = user_id(site.services, "local")?;
	let hash = users.password_hash(&local).await?;

	amend(site.services, without_password)?;

	for (name, ..) in ACCOUNTS {
		assert!(!told(site, &token(name), "").await?, "{name}");

		let reply = change(site, name, None).await?;

		refused(reply, StatusCode::FORBIDDEN, "M_FORBIDDEN").await?;
	}

	let reply = site
		.services
		.client
		.clients
		.default
		.post(password_url(site))
		.json(&json!({ "new_password": NEW_PASSWORD }))
		.send()
		.await?;

	refused(reply, StatusCode::FORBIDDEN, "M_FORBIDDEN").await?;

	assert_eq!(users.password_hash(&local).await?, hash);

	users.set_password(&local, Some(PASSWORD)).await?;

	assert_ne!(users.password_hash(&local).await?, hash);

	let ldap = user_id(site.services, "ldap")?;
	let reset = users.set_password(&ldap, Some(PASSWORD)).await;

	let refused = reset
		.as_ref()
		.is_err_and(|error| error.kind() == ErrorKind::InvalidParam);

	assert!(refused, "{reset:?}");

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn challenge(site: Site<'_>, name: &str) -> Result<Value> {
	let reply = change(site, name, None).await?;
	let body = answered(reply, StatusCode::UNAUTHORIZED).await?;

	Ok(serde_json::from_str(&body)?)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn change(site: Site<'_>, name: &str, auth: Option<Value>) -> Result<Response> {
	let body = auth
		.map(|auth| json!({ "new_password": NEW_PASSWORD, "auth": auth }))
		.unwrap_or_else(|| json!({ "new_password": NEW_PASSWORD }));

	client(site, &token(name))
		.request(Method::POST, &password_url(site), &body)
		.await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn told(site: Site<'_>, access_token: &str, query: &str) -> Result<bool> {
	let client = client(site, access_token);
	let url = client.url(&format!("capabilities{query}"));
	let reply = client
		.request(Method::GET, &url, &json!({}))
		.await?;

	let answer = accepted(reply).await?;

	answer["capabilities"]["m.change_password"]["enabled"]
		.as_bool()
		.ok_or_else(|| err!("no answer for m.change_password: {answer}"))
}

const fn client<'a>(Site { services, base }: Site<'a>, token: &'a str) -> Client<'a> {
	Client { services, base, token }
}

fn password_url(Site { base, .. }: Site<'_>) -> String {
	format!("{base}/_matrix/client/v3/account/password")
}

#[cfg(feature = "jwt_login")]
fn proof(services: &Services, name: &str) -> Result<String> {
	mint(SECRET, &user_id(services, name)?)
}

#[cfg(feature = "jwt_login")]
fn set_jwt<const ENABLE: bool>(mut config: Config) -> Config {
	config.jwt.enable = ENABLE;
	config
}

fn without_providers(mut config: Config) -> Config {
	config.identity_provider.clear();
	config
}

fn without_password(mut config: Config) -> Config {
	config.authentication.login.with_password = false;
	config
}
