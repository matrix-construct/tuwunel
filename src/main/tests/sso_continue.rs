#![cfg(test)]

#[expect(
	dead_code,
	reason = "Only listener readiness is shared with the client API harness."
)]
mod client;

#[path = "sso/confirm.rs"]
mod confirm;
mod fixture;

#[path = "fixture/markup.rs"]
mod markup;

#[path = "fixture/plain_stub.rs"]
mod plain_stub;

#[expect(
	dead_code,
	reason = "Provider flags and the account checks serve the other SSO tests."
)]
mod sso;

use std::time::Duration;

use reqwest::{Client, Response, StatusCode, Url, redirect::Policy};
use serde_json::json;
use tokio::time::sleep;
use tuwunel_core::Result;

use self::{
	confirm::{Confirmation, assert_policy, confirmation, press, sent_on},
	fixture::boot,
	plain_stub::{loopback, serve},
	sso::{authorize, complete, option, parameter, provider, stand_in::endpoints},
};

#[derive(Clone, Copy)]
struct Site<'a> {
	base: &'a str,
	client: &'a Client,
}

const IDP: &str = "continue-idp";
const LEGACY_IDP: &str = "continue-legacy";
const CALLBACK: &str = "_tuwunel/sso/callback";
const LEGACY_CALLBACK: &str = "_matrix/client/unstable/login/sso/callback";
const DESTINATION: &str = "https://client.example/callback";

const TOKEN_TTL: &str = "authentication.login.token_ttl=2000";
const OUTLASTS: Duration = Duration::from_millis(2500);

/// The login token of a confirmed sign-in is made when its user continues.
///
/// Time spent on the page therefore does not count against the token's
/// lifetime.
#[test]
fn sso_continue() -> Result {
	let (listener, issuer) = loopback()?;
	let callback = format!("https://localhost/{LEGACY_CALLBACK}/{LEGACY_IDP}");
	let options: Vec<_> = provider(IDP, "continue", &issuer)
		.into_iter()
		.chain(provider(LEGACY_IDP, "legacy", &issuer))
		.chain([
			option(LEGACY_IDP, "callback_url", &callback),
			"logging.enable=false".to_owned(),
			TOKEN_TTL.to_owned(),
		])
		.collect();

	let options = options.iter().map(String::as_str);

	boot("sso-continue", options, async move |services, base| {
		let client = Client::builder()
			.redirect(Policy::none())
			.timeout(Duration::from_secs(10))
			.build()?;

		let _stand_in = serve(services, listener, endpoints(issuer))?;
		let site = Site { base, client: &client };

		reading_time(site).await?;
		presses(site).await?;
		address_kept(site).await?;
		legacy_path(site).await
	})
}

#[tracing::instrument(level = "debug", skip_all)]
async fn reading_time(site: Site<'_>) -> Result {
	let form = sign_in(site, IDP, CALLBACK, "reader", DESTINATION).await?;

	sleep(OUTLASTS).await;

	let returned = sent_on(press(site.client, &form).await?).await?;

	assert_eq!(login(site, &returned).await?, StatusCode::OK, "after reading");

	Ok(())
}

/// A second press soon after the first works, each with a token of its own.
///
/// A late one, and a ticket nobody was given, get a page that says so.
#[tracing::instrument(level = "debug", skip_all)]
async fn presses(site: Site<'_>) -> Result {
	let form = sign_in(site, IDP, CALLBACK, "presser", DESTINATION).await?;
	let first = sent_on(press(site.client, &form).await?).await?;
	let second = sent_on(press(site.client, &form).await?).await?;

	assert_ne!(first, second);

	for returned in [first, second] {
		assert_eq!(login(site, &returned).await?, StatusCode::OK, "{returned}");
		assert_eq!(login(site, &returned).await?, StatusCode::FORBIDDEN, "{returned} again");
	}

	sleep(OUTLASTS).await;

	let made_up = Confirmation {
		ticket: "made-up".to_owned(),
		..form.clone()
	};

	for form in [form, made_up] {
		let answer = press(site.client, &form).await?;

		refused(answer, StatusCode::FORBIDDEN, "This page has expired").await?;
	}

	Ok(())
}

/// The address comes back as the client gave it, with one login token.
///
/// An app's own scheme can carry markup that no encoding hides, which the pages
/// show as text.
///
/// An address the server does not return to is refused before the ticket is
/// read, so the ticket stays as it was.
#[tracing::instrument(level = "debug", skip_all)]
async fn address_kept(site: Site<'_>) -> Result {
	let destination =
		"https://client.example/callback?a=1&loginToken=old&b={ticket}&c=%22'&d=%3Cb%3E#part";

	let form = sign_in(site, IDP, CALLBACK, "keeper", destination).await?;
	let address = "javascript:alert(1)".to_owned();
	let refusal = press(site.client, &Confirmation { address, ..form.clone() }).await?;

	refused(refusal, StatusCode::BAD_REQUEST, "cannot return").await?;
	sleep(OUTLASTS).await;

	let returned = sent_on(press(site.client, &form).await?).await?;
	let pairs: Vec<_> = returned.query_pairs().collect();
	let names: Vec<_> = pairs
		.iter()
		.map(|(name, _)| name.as_ref())
		.collect();
	let values: Vec<_> = pairs
		.iter()
		.map(|(_, value)| value.as_ref())
		.take(4)
		.collect();

	assert_eq!(names, ["a", "b", "c", "d", "loginToken"], "{returned}");
	assert_eq!(values, ["1", "{ticket}", "\"'", "<b>"], "{returned}");
	assert_eq!(returned.fragment(), Some("part"), "{returned}");
	assert_eq!(login(site, &returned).await?, StatusCode::OK, "{returned}");

	let markup = r#"im.example.app:"><b class="{ticket}">"#;
	let form = sign_in(site, IDP, CALLBACK, "marker", markup).await?;

	assert_eq!(form.address, markup);

	let returned = sent_on(press(site.client, &form).await?).await?;

	assert!(returned.as_str().starts_with(markup), "{returned}");

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn legacy_path(site: Site<'_>) -> Result {
	let form = sign_in(site, LEGACY_IDP, LEGACY_CALLBACK, "legacy", DESTINATION).await?;

	assert_eq!(form.action.path(), format!("/{LEGACY_CALLBACK}/{LEGACY_IDP}"));

	let returned = sent_on(press(site.client, &form).await?).await?;

	assert_eq!(login(site, &returned).await?, StatusCode::OK, "the legacy path");

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn sign_in(
	Site { base, client }: Site<'_>,
	idp: &str,
	path: &str,
	user: &str,
	destination: &str,
) -> Result<Confirmation> {
	let grant = authorize(client, base, idp, destination).await?;
	let callback = format!("{base}/{path}/{idp}");
	let code = format!("{user}.{}", grant.nonce);

	let page = complete(client, &callback, &grant, &code).await?;

	confirmation(page, user).await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn login(Site { base, client }: Site<'_>, returned: &Url) -> Result<StatusCode> {
	let token = parameter(returned, "loginToken");
	let response = client
		.post(format!("{base}/_matrix/client/v3/login"))
		.json(&json!({ "type": "m.login.token", "token": token }))
		.send()
		.await?;

	Ok(response.status())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn refused(answer: Response, status: StatusCode, message: &str) -> Result {
	assert_eq!(answer.status(), status, "{message}");
	assert_policy(&answer);

	let html = answer.text().await?;

	assert!(html.contains(message), "{html}");
	assert!(!html.contains("loginToken"), "{html}");

	Ok(())
}
