#![cfg(test)]

#[expect(
	dead_code,
	reason = "Only listener readiness is shared with the client API harness."
)]
mod client;

#[path = "fixture/config.rs"]
mod config;
mod fixture;
#[path = "fixture/restore.rs"]
mod restore;

#[path = "fixture/markup.rs"]
mod markup;

use std::iter::once;

use reqwest::{
	Client, Response, StatusCode, Url,
	header::{CONTENT_TYPE, LOCATION, SET_COOKIE},
	redirect::Policy,
};
use serde_json::Value;
use tuwunel_core::{Config, Result};
use tuwunel_service::Services;

use self::{config::amend, fixture::boot, markup::attributes, restore::restore};

#[derive(Clone, Copy)]
struct Site<'a> {
	services: &'a Services,
	base: &'a str,
	client: &'a Client,
}

#[derive(Debug, Eq, PartialEq)]
enum Outcome {
	/// At the provider on this host.
	Provider(String),

	/// On a page of this server, with this status.
	Page(StatusCode),

	/// In an error for a program to read, with this status.
	Error(StatusCode),
}

type Case<'a> = (&'a str, fn(Config) -> Config, Outcome);

const REDIRECT: &str = "/_matrix/client/v3/login/sso/redirect";

const ADDRESS: &str = "https://client.example/callback?a=1&b=%22two%22&c={query}#part";

/// The configured providers: key, client ID, brand, name and icon.
///
/// The second one's client ID needs encoding in a path, and its name escaping
/// in a page. Its icon is no `mxc://` address, so clients are not given it.
const PROVIDERS: [[&str; 5]; 2] =
	[["alpha", "alpha", "my-corp", "Alpha", "mxc://alpha.example/icon"], [
		"beta",
		"beta/idp",
		"my corp",
		"Beta <b> {providers}",
		"https://beta.example/icon.png",
	]];

/// The ID clients are given for `beta/idp`.
///
/// It is the SHA-256 digest of that client ID in URL-safe base64.
const BETA: &str = "ewn9X8U0MMII4zD-KzS6A1tVM9K9EYOE6l91SwKlm04";

/// A sign-in that names no provider asks the user, unless the configuration
/// answers already.
#[test]
fn sso_choice() -> Result {
	let options: Vec<_> = PROVIDERS
		.into_iter()
		.flat_map(|[key, client_id, brand, name, icon]| {
			let option =
				|field: &str, value: &str| format!("identity_provider.{key}.{field}=\"{value}\"");

			[
				option("client_id", client_id),
				option("client_secret", "test-secret"),
				option("brand", brand),
				option("name", name),
				option("icon", icon),
				option("issuer_url", &format!("https://{key}.example")),
				option("authorization_url", &format!("https://{key}.example/authorize")),
				format!("identity_provider.{key}.discovery=false"),
			]
		})
		.chain(["logging.enable=false".to_owned()])
		.collect();

	let options = options.iter().map(String::as_str);

	boot("sso-choice", options, async |services, base| {
		let client = Client::builder()
			.redirect(Policy::none())
			.build()?;

		let site = Site { services, base, client: &client };

		choices(site).await?;
		brands(site).await?;
		answers(site).await
	})
}

/// The page lists every provider in order, each link going on as the client
/// asked.
#[tracing::instrument(level = "debug", skip_all)]
async fn choices(site: Site<'_>) -> Result {
	let expected = Url::parse(ADDRESS)?;

	for (version, action) in [("v3", Some("register")), ("r0", None)] {
		let asked = |address| once(("redirectUrl", address)).chain(action.map(|a| ("action", a)));
		let path = format!("/_matrix/client/{version}/login/sso/redirect");
		let response = open(site, &path, asked(ADDRESS)).await?;
		let headers = response.headers();

		assert_eq!(response.status(), StatusCode::OK, "{version}");
		assert_eq!(headers.get(LOCATION), None, "{version}");
		assert_eq!(headers.get(SET_COOKIE), None, "{version}");
		assert_eq!(headers["cache-control"], "no-store", "{version}");
		assert_eq!(headers["referrer-policy"], "no-referrer", "{version}");

		let html = response.text().await?;

		assert!(html.contains("Beta &lt;b&gt; &#123;providers&#125;"), "{html}");

		let links: Vec<_> = attributes(&html, "href")
			.filter(|href| href.starts_with(REDIRECT))
			.map(|href| Url::parse(&format!("{}{href}", site.base)))
			.collect::<Result<_, _>>()?;

		let paths: Vec<_> = links.iter().map(Url::path).collect();

		assert_eq!(paths, [format!("{REDIRECT}/alpha"), format!("{REDIRECT}/beta%2Fidp")]);

		for (link, [key, ..]) in links.iter().zip(PROVIDERS) {
			let pairs: Vec<_> = link.query_pairs().into_owned().collect();
			let expected: Vec<_> = asked(expected.as_str())
				.map(|(name, value)| (name.to_owned(), value.to_owned()))
				.collect();

			assert_eq!(pairs, expected, "{version}: {link}");
			goes_to(site, link, key).await?;
		}
	}

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn goes_to(site: Site<'_>, link: &Url, key: &str) -> Result {
	let followed = site.client.get(link.clone()).send().await?;

	assert!(followed.headers().contains_key(SET_COOKIE), "{link}");
	assert_eq!(outcome(&followed)?, provider(key), "{link}");

	Ok(())
}

/// A brand outside its grammar is left out of the login flows, not its
/// provider.
///
/// A client ID outside the grammar is listed as its digest, and an icon at
/// another address than `mxc://` is left out too.
#[tracing::instrument(level = "debug", skip_all)]
async fn brands(site: Site<'_>) -> Result {
	let flows: Value = open(site, "/_matrix/client/v3/login", [])
		.await?
		.json()
		.await?;

	let listed = flows["flows"]
		.as_array()
		.into_iter()
		.flatten()
		.find(|flow| flow["type"] == "m.login.sso")
		.map(|flow| &flow["identity_providers"]);

	let listed: Vec<_> = listed
		.and_then(Value::as_array)
		.into_iter()
		.flatten()
		.map(|provider| {
			let sent = |field| provider.get(field).and_then(Value::as_str);

			(sent("id"), sent("name"), sent("brand"), sent("icon"))
		})
		.collect();

	let expected = [
		(Some("alpha"), Some("Alpha"), Some("my-corp"), Some("mxc://alpha.example/icon")),
		(Some(BETA), Some("Beta <b> {providers}"), None, None),
	];

	assert_eq!(listed, expected);

	Ok(())
}

/// Checks each configuration, with and without a provider's name.
///
/// A named provider overrides the default. The server checks the redirect
/// address before it looks up the provider.
#[tracing::instrument(level = "debug", skip_all)]
async fn answers(site: Site<'_>) -> Result {
	let choice = Outcome::Page(StatusCode::OK);
	let unknown = Outcome::Page(StatusCode::NOT_FOUND);
	let refused = Outcome::Error(StatusCode::BAD_REQUEST);

	assert_eq!(ask(site, "", ADDRESS).await?, choice, "several, none marked");
	assert_eq!(ask(site, "", "javascript:alert(1)").await?, refused, "a script address");
	assert_eq!(ask(site, "", "no address").await?, refused, "no address");
	assert_eq!(ask(site, "/alpha", ADDRESS).await?, provider("alpha"), "a client ID");
	assert_eq!(ask(site, "/my%20corp", ADDRESS).await?, provider("beta"), "a brand");
	assert_eq!(ask(site, "/gamma", ADDRESS).await?, unknown, "an unknown provider");
	assert_eq!(ask(site, "/gamma", "javascript:alert(1)").await?, refused, "both wrong");

	let cases: [Case<'_>; 5] = [
		("one marked", |config| marked(config, &["beta"]), provider("beta")),
		("all marked", |config| marked(config, &["alpha", "beta"]), provider("alpha")),
		("one configured", |config| kept(config, &["beta"]), provider("beta")),
		(
			"none configured",
			|config| kept(config, &[]),
			Outcome::Page(StatusCode::NOT_FOUND),
		),
		("a single button", single_sso, provider("alpha")),
	];

	for (case, change, expected) in cases {
		let original = amend(site.services, change)?;

		assert_eq!(ask(site, "", ADDRESS).await?, expected, "{case}");
		restore(site.services, &original)?;
	}

	amend(site.services, |mut config| {
		config
			.authentication
			.login
			.sso_custom_providers_page = true;

		config
	})?;

	assert!(
		matches!(ask(site, "", ADDRESS).await?, Outcome::Error(_)),
		"a page of the operator's own"
	);

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn ask(site: Site<'_>, provider: &str, address: &str) -> Result<Outcome> {
	let path = format!("{REDIRECT}{provider}");
	let response = open(site, &path, [("redirectUrl", address)]).await?;

	outcome(&response)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn open<'a, Query>(site: Site<'_>, path: &str, query: Query) -> Result<Response>
where
	Query: IntoIterator<Item = (&'a str, &'a str)>,
{
	let query: Vec<_> = query.into_iter().collect();

	site.client
		.get(format!("{}{path}", site.base))
		.query(&query)
		.send()
		.await
		.map_err(Into::into)
}

fn outcome(response: &Response) -> Result<Outcome> {
	let status = response.status();
	let header = |name| {
		response
			.headers()
			.get(name)
			.and_then(|value| value.to_str().ok())
	};

	if let Some(location) = header(LOCATION) {
		let host = Url::parse(location)?
			.host_str()
			.unwrap_or_default()
			.to_owned();

		return Ok(Outcome::Provider(host));
	}

	let page = header(CONTENT_TYPE).is_some_and(|value| value.starts_with("text/html"));

	let outcome = if page {
		Outcome::Page(status)
	} else {
		Outcome::Error(status)
	};

	Ok(outcome)
}

fn provider(key: &str) -> Outcome { Outcome::Provider(format!("{key}.example")) }

fn marked(mut config: Config, keys: &[&str]) -> Config {
	for (key, provider) in &mut config.identity_provider {
		provider.default = keys.contains(&key.as_str());
	}

	config
}

fn kept(mut config: Config, keys: &[&str]) -> Config {
	config
		.identity_provider
		.retain(|key, _| keys.contains(&key.as_str()));

	config
}

fn single_sso(mut config: Config) -> Config {
	config.authentication.login.single_sso = true;
	config
}
