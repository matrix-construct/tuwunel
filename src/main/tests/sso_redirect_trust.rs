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

use futures::TryStreamExt;
use reqwest::{
	Client, Response, StatusCode, Url,
	header::{COOKIE, LOCATION, SET_COOKIE},
	redirect::Policy,
};
use serde_json::json;
use tuwunel_core::{
	Result,
	ruma::{
		UserId,
		api::client::uiaa::{AuthFlow, AuthType, UiaaInfo},
	},
	utils::{BoolExt, IterStream, future::OptionFutureExt},
};
use tuwunel_service::{Services, users::LoginTokenPurpose};

use self::{
	confirm::{Confirmation, assert_policy, confirmation, press, sent_on},
	fixture::boot,
	plain_stub::{loopback, serve},
	sso::{authorize, complete, location, parameter, provider, stand_in::endpoints},
};

#[derive(Clone, Copy)]
struct Site<'a> {
	services: &'a Services,
	base: &'a str,
	client: &'a Client,
}

const IDP: &str = "trust-idp";
const SUB: &str = "trustee";
const CALLBACK: &str = "_tuwunel/sso/callback";
const LISTED: &str = "client.example";
const LISTED_SCHEME: &str = "element";
const SCHEME_ONLY: &str = "com.example.client";
const APPROVED: &str = "approved.example";

const PURPOSES: [LoginTokenPurpose; 5] = [
	LoginTokenPurpose::Login,
	LoginTokenPurpose::Complete,
	LoginTokenPurpose::Account,
	LoginTokenPurpose::Device,
	LoginTokenPurpose::Confirm,
];

/// The server's own public base URL, which is also the OIDC issuer.
///
/// Nothing listens there: the callback reads it only to decide where a
/// sign-in may return directly.
const ORIGIN: &str = "https://matrix.example";

/// Whether this build serves the OIDC pages.
///
/// Without `oidc`, `well_known.client` beside a provider prevents startup, so
/// the option is set only where the pages exist. Elsewhere their addresses are
/// ordinary destinations, which get the confirmation page.
const OWN_PAGES: bool = cfg!(feature = "oidc");

/// A finished sign-in skips the confirmation page only for the server's own
/// sign-in pages, the redirect allowlist and the approved redirect hosts.
///
/// With `well_known.client` set, a sign-in bound for one of the three pages the
/// OIDC flows send through SSO, for a host listed in either list over `https`,
/// or for a listed scheme returns there directly with its login token. Any other destination,
/// another address on the server's own origin or the listed non-loopback host
/// over `http` or another scheme included, gets the page asking the user to
/// continue. A scheme listed with a trailing colon names no host, so the
/// `https` host of that spelling gets the page too. A token bound for one of
/// the pages works at that page alone, and one bound for a client only at
/// `/login`.
#[test]
fn sso_redirect_trust() -> Result {
	let (listener, issuer) = loopback()?;
	let options: Vec<_> = provider(IDP, "trust", &issuer)
		.into_iter()
		.chain([
			"logging.enable=false".to_owned(),
			format!(
				"authentication.oidc.registration_allowed_redirect_hosts=[\"{LISTED}\", \
				 \"{LISTED_SCHEME}\", \"{SCHEME_ONLY}:\"]"
			),
			format!("authentication.oidc.approved_redirect_hosts=[\"{APPROVED}\"]"),
		])
		.chain(OWN_PAGES.then(|| format!("well_known.client=\"{ORIGIN}\"")))
		.collect();

	let options = options.iter().map(String::as_str);

	boot("sso-redirect-trust", options, async move |services, base| {
		let client = Client::builder()
			.redirect(Policy::none())
			.timeout(Duration::from_secs(10))
			.build()?;

		let _stand_in = serve(services, listener, endpoints(issuer))?;

		exercise(Site { services, base, client: &client }).await
	})
}

async fn exercise(site: Site<'_>) -> Result {
	let own_page = async |page: &str, purpose| {
		let destination = format!("{ORIGIN}/_tuwunel/oidc/{page}");

		OWN_PAGES
			.then_async(|| direct(site, &destination, purpose))
			.unwrap_or_else_async(|| confirmed(site, &destination))
			.await
	};

	own_page("_complete?oidc_req_id=request", LoginTokenPurpose::Complete).await?;
	own_page("account_callback?action=profile", LoginTokenPurpose::Account).await?;
	own_page("device_callback?user_code=BCDF-GHJK", LoginTokenPurpose::Device).await?;
	OWN_PAGES
		.then_async(|| key_reset(site))
		.unwrap_or(Ok(()))
		.await?;

	refused(site).await?;
	direct(site, &format!("https://{LISTED}/callback"), LoginTokenPurpose::Login).await?;
	confirmed(site, &format!("http://{LISTED}/callback")).await?;
	confirmed(site, &format!("{LISTED_SCHEME}x://{LISTED}/callback")).await?;
	direct(site, &format!("{LISTED_SCHEME}://connect"), LoginTokenPurpose::Login).await?;
	direct(site, &format!("{SCHEME_ONLY}:/callback"), LoginTokenPurpose::Login).await?;
	confirmed(site, &format!("https://{SCHEME_ONLY}/callback")).await?;
	direct(site, &format!("https://{APPROVED}/callback"), LoginTokenPurpose::Login).await?;
	confirmed(site, &format!("http://{APPROVED}/callback")).await?;
	confirmed(site, &format!("{ORIGIN}/reports/authored.html")).await?;
	confirmed(site, "https://elsewhere.example/callback").await
}

/// A sign-in for a key reset's session leads to the account page, and approves
/// nothing.
///
/// Only that page asks whether to reset the keys. The browser needs no login
/// token there, since the page signs the user in itself.
#[tracing::instrument(level = "debug", skip_all)]
async fn key_reset(site: Site<'_>) -> Result {
	let users = &site.services.users;
	let uiaa = &site.services.uiaa;
	let user = UserId::parse_with_server_name(SUB, site.services.globals.server_name())?;
	let session = "redirect-trust-key-reset-session";
	let info = UiaaInfo {
		flows: vec![AuthFlow::new(vec![AuthType::OAuth])],
		session: Some(session.to_owned()),
		..Default::default()
	};

	uiaa.update_uiaa_session(&user, "RESETDEVICE".into(), session, Some(&info));

	let response = sign_in(site, &format!("uiaa:{session}")).await?;
	let page = format!("{ORIGIN}/_tuwunel/oidc/account?action=org.matrix.cross_signing_reset");
	let stored = uiaa.get_uiaa_session_by_session_id(session).await;

	assert_eq!(response.status(), StatusCode::FOUND);
	assert!(!users.can_replace_cross_signing_keys(&user).await, "nobody approved the reset");
	assert!(stored.is_some_and(|(.., info)| info.completed.is_empty()));
	assert_eq!(response.headers()[LOCATION], page.as_str());

	Ok(())
}

/// A sign-in the provider refused returns to the page that can tell the client,
/// with an error in place of a login token.
///
/// Only the completion page takes an error, so the callback refuses any other
/// destination itself. Without the browser's cookie it refuses them all.
#[tracing::instrument(level = "debug", skip_all)]
async fn refused(Site { base, client, .. }: Site<'_>) -> Result {
	let callback = format!("{base}/{CALLBACK}/{IDP}");
	let completion = format!("{ORIGIN}/_tuwunel/oidc/_complete?oidc_req_id=request");
	let account = format!("{ORIGIN}/_tuwunel/oidc/account_callback?action=profile");
	let listed = format!("https://{LISTED}/callback");

	for (destination, reported) in [(&completion, OWN_PAGES), (&account, false), (&listed, false)]
	{
		let grant = authorize(client, base, IDP, destination).await?;
		let request = client
			.get(&callback)
			.query(&[("state", grant.state.as_str()), ("error", "access_denied")]);

		let forged = request
			.try_clone()
			.expect("a request without a body")
			.send()
			.await?;

		assert!(forged.status().is_client_error(), "{destination}: without the cookie");
		assert_eq!(forged.headers().get(LOCATION), None, "{destination}: without the cookie");

		let response = request
			.header(COOKIE, &grant.cookie)
			.send()
			.await?;

		if !reported {
			assert_eq!(response.status(), StatusCode::FORBIDDEN, "{destination}");
			assert_eq!(response.headers().get(LOCATION), None, "{destination}");
			continue;
		}

		let expected = Url::parse_with_params(destination, [("error", "access_denied")])?;

		assert_eq!(response.status(), StatusCode::FOUND, "{destination}");
		assert_eq!(location(&response)?, expected, "{destination}");
		assert!(response.headers().contains_key(SET_COOKIE), "{destination}");
	}

	Ok(())
}

/// A sign-in bound for `destination` returns there directly.
///
/// The response is a `302` to the destination with a login token appended.
/// Every other receiver this build serves refuses the token and leaves it
/// unspent; redeemed through the users service for `purpose`, it then
/// resolves to the provider's subject.
async fn direct(site: Site<'_>, destination: &str, purpose: LoginTokenPurpose) -> Result {
	let response = sign_in(site, destination).await?;
	let redirect = location(&response)?;
	let token = parameter(&redirect, "loginToken");
	let expected = Url::parse_with_params(destination, [("loginToken", &token)])?;

	assert_eq!(response.status(), StatusCode::FOUND, "{destination}");
	assert_eq!(redirect, expected, "{destination}");
	accepted_only(site, destination, &token, purpose).await?;

	let user_id = site
		.services
		.users
		.find_from_login_token(&token, purpose)
		.await?;

	assert_eq!(user_id.localpart(), SUB, "{destination}");

	Ok(())
}

/// Every receiver but the one `purpose` names refuses `token`.
///
/// Without the OIDC pages, only `/login` and the confirmation form receive one.
#[tracing::instrument(level = "debug", skip_all)]
async fn accepted_only(
	site: Site<'_>,
	destination: &str,
	token: &str,
	purpose: LoginTokenPurpose,
) -> Result {
	let elsewhere = [LoginTokenPurpose::Login, LoginTokenPurpose::Confirm];

	PURPOSES
		.into_iter()
		.filter(|receiver| receiver.ne(&purpose))
		.filter(|receiver| OWN_PAGES || elsewhere.contains(receiver))
		.try_stream()
		.try_for_each(async |receiver| {
			let status = present(site, token, receiver).await?;
			let refusal = match receiver {
				| LoginTokenPurpose::Complete => StatusCode::OK,
				| _ => StatusCode::FORBIDDEN,
			};

			assert_eq!(status, refusal, "{destination}: presented at {receiver:?}");

			Ok(())
		})
		.await
}

/// Presents `token` where `receiver` names and returns the response status.
///
/// `/login`, the account page, the consent page and the confirmation form refuse
/// a token issued for another page with `403`. A refusal at the completion page answers `200`
/// whether or not it could spend the token, so only the token surviving shows
/// that it was refused.
async fn present(site: Site<'_>, token: &str, receiver: LoginTokenPurpose) -> Result<StatusCode> {
	let Site { base, client, .. } = site;
	let page = |path: &str| format!("{base}/_tuwunel/oidc/{path}");
	let request = match receiver {
		| LoginTokenPurpose::Login => client
			.post(format!("{base}/_matrix/client/v3/login"))
			.json(&json!({ "type": "m.login.token", "token": token })),
		| LoginTokenPurpose::Account => client
			.get(page("account_callback"))
			.query(&[("action", "org.matrix.profile"), ("loginToken", token)]),
		| LoginTokenPurpose::Device => client
			.get(page("device_callback"))
			.query(&[("user_code", "BCDF-GHJK"), ("loginToken", token)]),
		| LoginTokenPurpose::Complete => client.post(page("_complete")).form(&[
			("oidc_req_id", "stale"),
			("loginToken", token),
			("action", "deny"),
		]),
		| LoginTokenPurpose::Confirm => client
			.post(format!("{base}/{CALLBACK}/{IDP}"))
			.form(&[("ticket", token), ("redirectUrl", "https://elsewhere.example/")]),
	};

	Ok(request.send().await?.status())
}

/// A sign-in bound for `destination` stops at the confirmation page.
///
/// The response carries no `Location` header, and the page names the
/// destination the user would continue to, without its query. Its ticket signs in
/// nowhere. Continuing leads to the destination with a login token for `/login`
/// alone.
async fn confirmed(site: Site<'_>, destination: &str) -> Result {
	let response = sign_in(site, destination).await?;
	let status = response.status();
	let redirect = response.headers().get(LOCATION).cloned();

	assert_eq!(redirect, None, "{destination} redirected without confirmation");
	assert_eq!(status, StatusCode::OK, "{destination}");

	let form = confirmation(response, SUB).await?;

	assert_eq!(form.action.path(), format!("/{CALLBACK}/{IDP}"), "{destination}");
	assert_eq!(form.action.query().unwrap_or_default(), "", "{destination}");
	assert_eq!(Url::parse(&form.address)?, Url::parse(destination)?);
	accepted_only(site, destination, &form.ticket, LoginTokenPurpose::Confirm).await?;
	own_pages_get_no_token(site, &form).await?;

	let returned = sent_on(press(site.client, &form).await?).await?;
	let token = parameter(&returned, "loginToken");
	let expected = Url::parse_with_params(destination, [("loginToken", &token)])?;

	assert_eq!(returned, expected, "{destination}");
	accepted_only(site, destination, &token, LoginTokenPurpose::Login).await?;

	let status = present(site, &token, LoginTokenPurpose::Login).await?;

	assert_eq!(status, StatusCode::OK, "{destination}: signing in");

	Ok(())
}

/// A ticket posted with the address of one of the server's own pages is refused
/// and stays good.
///
/// A token for such a page can do more than sign in.
#[tracing::instrument(level = "debug", skip_all)]
async fn own_pages_get_no_token(site: Site<'_>, form: &Confirmation) -> Result {
	let account = format!("{ORIGIN}/_tuwunel/oidc/account_callback?action=profile");
	let answer = press(site.client, &Confirmation { address: account, ..form.clone() }).await?;

	if !OWN_PAGES {
		return Ok(());
	}

	assert_eq!(answer.status(), StatusCode::BAD_REQUEST);
	assert_policy(&answer);
	assert!(!answer.text().await?.contains("loginToken"));

	Ok(())
}

async fn sign_in(site: Site<'_>, destination: &str) -> Result<Response> {
	let Site { base, client, .. } = site;
	let grant = authorize(client, base, IDP, destination).await?;
	let callback = format!("{base}/{CALLBACK}/{IDP}");
	let code = format!("{SUB}.{}", grant.nonce);

	complete(client, &callback, &grant, &code).await
}
