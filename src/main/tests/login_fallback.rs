#![cfg(test)]

#[expect(
	dead_code,
	reason = "Only listener readiness is shared with the client API harness."
)]
mod client;

#[path = "fixture/config.rs"]
mod config;
#[path = "sso/confirm.rs"]
mod confirm;
mod fixture;
#[path = "fixture/restore.rs"]
mod restore;

#[path = "fixture/markup.rs"]
mod markup;

#[path = "fixture/plain_stub.rs"]
mod plain_stub;

#[expect(
	dead_code,
	reason = "Provider flags and the account checks serve the other SSO tests."
)]
mod sso;

use std::{convert::identity, time::Duration};

use reqwest::{Client, Response, StatusCode, header::LOCATION, redirect::Policy};
use serde_json::{Value, json};
use tuwunel_core::{Config, Result};
use tuwunel_service::Services;

use self::{
	config::amend,
	confirm::{confirmation, press, sent_on},
	fixture::boot,
	markup::attributes,
	plain_stub::{loopback, serve},
	restore::restore,
	sso::{authorize, complete, option, parameter, provider, stand_in::endpoints},
};

#[derive(Clone, Copy)]
struct Site<'a> {
	services: &'a Services,
	base: &'a str,
	client: &'a Client,
}

/// A configuration and what it leaves to sign in with.
///
/// The two flags say whether a token and a password are accepted. The last
/// field is the link to a provider, if the page has one.
type Case<'a> = (&'a str, fn(Config) -> Config, bool, bool, Option<&'a str>);

const IDP: &str = "fallback-idp";
const PAGE: &str = "/_matrix/static/client/login/";
const SCRIPT: &str = "/_matrix/static/client/login/login.js";
const REDIRECT: &str = "/_matrix/client/v3/login/sso/redirect";

/// The login fallback page signs a user in and hands the answer to the client.
///
/// These cases cover what the server sends. Its script runs in a browser alone.
#[test]
fn login_fallback() -> Result {
	let (listener, issuer) = loopback()?;
	let options: Vec<_> = provider(IDP, "fallback", &issuer)
		.into_iter()
		.chain([option(IDP, "name", "Provider <b> {options}"), "logging.enable=false".to_owned()])
		.collect();

	let options = options.iter().map(String::as_str);

	boot("login-fallback", options, async move |services, base| {
		let client = Client::builder()
			.redirect(Policy::none())
			.timeout(Duration::from_secs(10))
			.build()?;

		let _stand_in = serve(services, listener, endpoints(issuer))?;
		let site = Site { services, base, client: &client };

		page_and_script(site).await?;
		follows_the_flows(site).await?;
		signs_in_through_a_provider(site).await
	})
}

/// The page is the same whatever the request says, at both its addresses.
///
/// Its policy lets it run the server's own script and reach the server, and
/// lets no form go anywhere.
#[tracing::instrument(level = "debug", skip_all)]
async fn page_and_script(site: Site<'_>) -> Result {
	let plain = get(site, PAGE).await?;
	let headers = plain.headers().clone();
	let policy = headers["content-security-policy"]
		.to_str()
		.expect("header text");
	let html = plain.text().await?;

	for directive in [
		"default-src 'none'",
		"script-src 'self'",
		"style-src 'self'",
		"connect-src 'self'",
		"form-action 'none'",
		"frame-ancestors 'none'",
		"base-uri 'none'",
	] {
		assert!(policy.split("; ").any(|part| part == directive), "{directive}: {policy}");
	}

	assert_eq!(headers["cache-control"], "no-store");
	assert_eq!(headers["referrer-policy"], "no-referrer");
	assert!(attributes(&html, "src").eq([SCRIPT]), "{html}");
	assert!(html.contains("Provider &lt;b&gt; &#123;options&#125;"), "{html}");

	let smuggled = "?device_id=smuggled&type=smuggled&password=smuggled&loginToken=smuggled";

	for address in [PAGE.trim_end_matches('/').to_owned(), format!("{PAGE}{smuggled}")] {
		assert_eq!(get(site, &address).await?.text().await?, html, "{address}");
	}

	let script = get(site, SCRIPT).await?;

	assert!(
		script.headers()["content-type"]
			.to_str()
			.expect("header text")
			.starts_with("application/javascript")
	);

	Ok(())
}

/// `GET /login` and the page offer the same ways to sign in.
///
/// Without token sign-in there is no provider to offer either, since such a
/// sign-in ends with a token.
#[tracing::instrument(level = "debug", skip_all)]
async fn follows_the_flows(site: Site<'_>) -> Result {
	let named = format!("{REDIRECT}/{IDP}");
	let cases: [Case<'_>; 5] = [
		("as configured", identity, true, true, Some(&named)),
		("no password login", without_password, true, false, Some(&named)),
		("no token login", without_token, false, true, None),
		("a single button", single_sso, true, true, Some(REDIRECT)),
		(
			"nothing",
			|config| without_password(without_providers(config)),
			true,
			false,
			None,
		),
	];

	for (case, change, token, password, link) in cases {
		let original = amend(site.services, change)?;
		let html = get(site, PAGE).await?.text().await?;
		let links: Vec<_> = attributes(&html, "href")
			.filter(|href| href.starts_with(REDIRECT))
			.collect();

		assert_eq!(html.contains("<form"), password, "{case}: {html}");
		assert!(links.iter().map(String::as_str).eq(link), "{case}: {links:?}");
		assert_eq!(html.contains("offers no way"), !password && link.is_none(), "{case}");

		let listed: Value = get(site, "/_matrix/client/v3/login")
			.await?
			.json()
			.await?;

		let types: Vec<_> = listed["flows"]
			.as_array()
			.expect("login flows")
			.iter()
			.map(|flow| flow["type"].as_str().expect("login type"))
			.collect();

		for (login_type, expected) in [
			("m.login.application_service", true),
			("m.login.token", token),
			("m.login.password", password),
			("m.login.sso", link.is_some()),
		] {
			assert_eq!(types.contains(&login_type), expected, "{case}: {types:?}");
		}

		restore(site.services, &original)?;
	}

	Ok(())
}

/// A sign-in through a provider comes back to the page with its query.
///
/// The client uses the returned login token and its original device ID to keep
/// its encryption keys.
#[tracing::instrument(level = "debug", skip_all)]
async fn signs_in_through_a_provider(site: Site<'_>) -> Result {
	let Site { base, client, .. } = site;
	let destination = format!("{base}{PAGE}?device_id=FALLBACK");
	let grant = authorize(client, base, IDP, &destination).await?;
	let callback = format!("{base}/_tuwunel/sso/callback/{IDP}");
	let code = format!("fallback-user.{}", grant.nonce);
	let asked = complete(client, &callback, &grant, &code).await?;

	assert_eq!(asked.headers().get(LOCATION), None);

	let form = confirmation(asked, "fallback-user").await?;
	let page = sent_on(press(client, &form).await?).await?;

	assert_eq!(page.path(), PAGE);

	let device_id = parameter(&page, "device_id");

	assert_eq!(device_id, "FALLBACK");

	let body = json!({
		"type": "m.login.token",
		"token": parameter(&page, "loginToken"),
		"device_id": device_id,
	});

	let login: Value = client
		.post(format!("{base}/_matrix/client/v3/login"))
		.json(&body)
		.send()
		.await?
		.json()
		.await?;

	assert_eq!(login["device_id"], "FALLBACK", "{login}");

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn get(site: Site<'_>, path: &str) -> Result<Response> {
	let response = site
		.client
		.get(format!("{}{path}", site.base))
		.send()
		.await?;

	assert_eq!(response.status(), StatusCode::OK, "{path}");

	Ok(response)
}

fn without_password(mut config: Config) -> Config {
	config.authentication.login.with_password = false;
	config
}

fn without_token(mut config: Config) -> Config {
	config.authentication.login.via_token = false;
	config
}

fn single_sso(mut config: Config) -> Config {
	config.authentication.login.single_sso = true;
	config
}

fn without_providers(mut config: Config) -> Config {
	config.identity_provider.clear();
	config
}
