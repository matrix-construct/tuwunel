//! A provider whose client ID does not fit the grammar for provider IDs.
//!
//! Clients are given a digest of it and start their sign-ins with that, while
//! links and sign-ins from before keep naming the client ID.

#![cfg(test)]
#![cfg(feature = "oidc")]

#[expect(
	dead_code,
	reason = "Only the raw requests and the readiness probe are used."
)]
mod client;
mod fixture;

#[path = "client/get.rs"]
#[expect(dead_code, reason = "Only the raw GET is used.")]
mod get;

#[path = "fixture/markup.rs"]
mod markup;

#[path = "fixture/plain_stub.rs"]
mod plain_stub;

#[expect(
	dead_code,
	reason = "The redirect to the provider is read here before its grant is."
)]
mod sso;

use std::time::Duration;

use reqwest::{Client as Browser, Response, StatusCode, header::LOCATION, redirect::Policy};
use serde_json::{Value, json};
use tuwunel_core::{Result, err, ruma::UserId, utils::url::url_encode};
use tuwunel_service::{Services, users::NewDevice};

use self::{
	client::Client,
	fixture::boot,
	markup::attributes,
	plain_stub::{loopback, serve},
	sso::{CLIENT, complete, grant, location, option, parameter, signed_in, stand_in::endpoints},
};

#[derive(Clone, Copy)]
struct Site<'a> {
	services: &'a Services,
	base: &'a str,
	browser: &'a Browser,
}

const CLIENT_ID: &str = "staff:1@idp";

/// The ID clients are given for [`CLIENT_ID`].
///
/// The server encodes the SHA-256 digest of the client ID in URL-safe base64.
const PUBLISHED: &str = "jZ1MfqzzKPgoI6IrA0qMiYM9P-Qmzm3P6Ee8NKhFSyA";
const BRAND: &str = "staffing";
const CALLBACK: &str = "/_tuwunel/sso/callback/staff:1@idp";

/// The provider is listed under a digest of its client ID.
///
/// A sign-in started by that, by the client ID or by the brand is finished,
/// while everything stored and sent to the provider keeps the client ID.
#[test]
#[tracing::instrument(level = "debug", skip_all)]
fn sso_provider_id() -> Result {
	let (listener, issuer) = loopback()?;
	let options = [
		option("staff", "client_id", CLIENT_ID),
		option("staff", "client_secret", "test-secret"),
		option("staff", "brand", BRAND),
		option("staff", "issuer_url", &issuer),
		"well_known.client=\"https://localhost\"".to_owned(),
		"authentication.oidc.registration_allowed_redirect_hosts=[\"client.example\"]".to_owned(),
		"registration.grant_admin_to_first_user=false".to_owned(),
		"logging.enable=false".to_owned(),
	];

	let options = options.iter().map(String::as_str);

	boot("sso-provider-id", options, async move |services, base| {
		let browser = Browser::builder()
			.redirect(Policy::none())
			.timeout(Duration::from_secs(10))
			.build()?;

		let _stand_in = serve(services, listener, endpoints(issuer))?;
		let site = Site { services, base, browser: &browser };

		listed(site).await?;

		for id in [PUBLISHED, CLIENT_ID, BRAND] {
			let response = sign_in(site, id, CLIENT).await?;
			let user_id = signed_in(services, &response).await?;

			assert_eq!(user_id.localpart(), "worker", "{id}");
		}

		authenticated_again(site).await
	})
}

#[tracing::instrument(level = "debug", skip_all)]
async fn listed(Site { base, browser, .. }: Site<'_>) -> Result {
	let response = browser
		.get(format!("{base}/_matrix/client/v3/login"))
		.send()
		.await?;

	let login: Value = response.json().await?;
	let sso = login["flows"]
		.as_array()
		.into_iter()
		.flatten()
		.find(|flow| flow["type"] == "m.login.sso")
		.ok_or_else(|| err!("single sign-on is not listed: {login}"))?;

	assert_eq!(sso["identity_providers"][0]["id"], PUBLISHED, "{sso}");

	Ok(())
}

/// The challenge names the provider by the same ID, and its page leads there.
///
/// A sign-in by that ID completes the challenge of the user who asked for it.
#[tracing::instrument(level = "debug", skip_all)]
async fn authenticated_again(site @ Site { services, base, .. }: Site<'_>) -> Result {
	const TOKEN: &str = "sso-provider-id-worker-access-token-00";

	let user_id = UserId::parse_with_server_name("worker", services.globals.server_name())?;
	let device = NewDevice {
		access_token: Some(TOKEN),
		..Default::default()
	};

	services
		.users
		.create_device(&user_id, device)
		.await?;

	let client = Client { services, base, token: TOKEN };
	let deactivate = client.url("account/deactivate");
	let response = client.post_url(&deactivate, &json!({})).await?;

	assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

	let challenge: Value = response.json().await?;
	let provider = &challenge["params"]["m.login.sso"]["identity_providers"][0];
	let session = challenge["session"]
		.as_str()
		.expect("a session to complete");

	assert_eq!(provider["id"], PUBLISHED, "{challenge}");

	let page = client
		.get_url(&client.url(&format!("auth/m.login.sso/fallback/web?session={session}")))
		.await?
		.text()
		.await?;

	let redirect = format!("/_matrix/client/v3/login/sso/redirect/{PUBLISHED}?");

	assert!(attributes(&page, "href").any(|href| href.starts_with(&redirect)), "{page}");

	let finished = sign_in(site, PUBLISHED, &format!("uiaa:{session}")).await?;

	assert_eq!(finished.status(), StatusCode::FOUND);
	assert!(
		finished.headers()[LOCATION]
			.to_str()
			.is_ok_and(|address| address.contains(session)),
		"{finished:?}"
	);

	let auth = json!({ "auth": { "session": session } });
	let accepted = client.post_url(&deactivate, &auth).await?;

	assert_eq!(accepted.status(), StatusCode::OK);

	Ok(())
}

/// Signs in at the provider named `id`, bound for `destination`.
///
/// Whichever ID names it, the session and the provider hold the client ID.
#[tracing::instrument(level = "debug", skip_all)]
async fn sign_in(
	Site { services, base, browser }: Site<'_>,
	id: &str,
	destination: &str,
) -> Result<Response> {
	let redirect = browser
		.get(format!("{base}/_matrix/client/v3/login/sso/redirect/{}", url_encode(id)))
		.query(&[("redirectUrl", destination)])
		.send()
		.await?;

	let grant = grant(&redirect)?;
	let provider = location(&redirect)?;
	let stored = services.oauth.sessions.get(&grant.state).await?;

	assert_eq!(parameter(&provider, "client_id"), CLIENT_ID, "{id}");
	assert_eq!(parameter(&provider, "redirect_uri"), format!("https://localhost{CALLBACK}"));
	assert_eq!(stored.idp_id.as_deref(), Some(CLIENT_ID), "{id}");

	let code = format!("worker.{}", grant.nonce);

	complete(browser, &format!("{base}{CALLBACK}"), &grant, &code).await
}
