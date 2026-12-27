use std::sync::Arc;

use reqwest::{Response, Url, header::LOCATION};
use serde_json::{from_value, json};
use tuwunel_core::{Config, Result, config::IdentityProvider, err};

use super::{Site, config::amend, parameter, request, sign_up::advertises_create};

struct Case {
	name: &'static str,
	change: fn(Config) -> Config,

	/// Whether clients are told that they may ask for sign-up.
	advertised: bool,

	/// The prompt that reaches the provider when a client asks for it.
	forwarded: Option<&'static str>,
}

const CREATE: Option<&str> = Some("create");

const CASES: [Case; 4] = [
	Case {
		name: "the default forwards",
		change: |config| with(config, "alpha", forwarding),
		advertised: true,
		forwarded: CREATE,
	},
	Case {
		name: "only another one forwards",
		change: |config| with(config, "beta", forwarding),
		advertised: false,
		forwarded: None,
	},
	Case {
		name: "the one marked as default forwards",
		change: |config| with(config, "beta", forwarding_default),
		advertised: true,
		forwarded: CREATE,
	},
	Case {
		name: "the default makes no accounts",
		change: |config| with(config, "alpha", forwarding_closed),
		advertised: false,
		forwarded: CREATE,
	},
];

/// Without the built-in page, sign-up is offered only while the default
/// provider takes it.
///
/// A client's `prompt=create` reaches a provider that is configured to be told,
/// and a sign-in without it asks for nothing. With the built-in page, what that
/// page can do decides, and a request naming a provider still carries the hint.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn provider_sign_up(site: &Site<'_>) -> Result {
	let original = reload(site, with_providers).await?;

	for Case { name, change, advertised, forwarded } in CASES {
		let before = reload(site, change).await?;

		let prompt = upstream_prompt(site, &[("prompt", "create")]).await?;
		let unasked = upstream_prompt(site, &[]).await?;

		assert_eq!(advertises_create(site).await?, advertised, "{name}");
		assert_eq!(prompt.as_deref(), forwarded, "{name}");
		assert_eq!(unasked, None, "{name}: no prompt");

		reload(site, |_| Config::clone(&before)).await?;
	}

	reload(site, with_built_in_page).await?;

	let named = [("prompt", "create"), ("idp_id", "alpha")];
	let prompt = upstream_prompt(site, &named).await?;

	assert!(!advertises_create(site).await?, "the built-in page takes no sign-up");
	assert_eq!(prompt.as_deref(), CREATE, "a named provider");

	reload(site, |_| Config::clone(&original)).await?;

	Ok(())
}

/// Changes the configuration as a reload does.
///
/// The server caches a provider at its first use. Clearing that cache keeps the
/// settings of one case out of the next.
#[tracing::instrument(level = "debug", skip_all)]
async fn reload<Change>(site: &Site<'_>, change: Change) -> Result<Arc<Config>>
where
	Change: FnOnce(Config) -> Config,
{
	let previous = amend(site.services, change)?;

	site.services.oauth.providers.clear().await;

	Ok(previous)
}

fn with_providers(mut config: Config) -> Config {
	config.authentication.oidc.native_auth = false;
	config.identity_provider = ["alpha", "beta"]
		.into_iter()
		.map(|key| {
			let provider = json!({
				"brand": key,
				"client_id": key,
				"client_secret": "test-secret",
				"issuer_url": format!("https://{key}.example"),
				"authorization_url": format!("https://{key}.example/authorize"),
				"discovery": false,
			});

			(key.to_owned(), from_value(provider).expect("a valid provider"))
		})
		.collect();

	config
}

#[tracing::instrument(level = "debug", skip_all)]
async fn upstream_prompt(site: &Site<'_>, extra: &[(&str, &str)]) -> Result<Option<String>> {
	let client_id = site.register_app().await?;
	let query = [&request(&client_id)[..], extra].concat();
	let redirect = location(&site.get("authorize", &query).await?)?;
	let query = redirect.query().unwrap_or_default();
	let response = site
		.client
		.get(format!("{}{}?{query}", site.base, redirect.path()))
		.send()
		.await?;

	let provider = location(&response)?;

	assert_eq!(provider.path(), "/authorize", "not at a provider: {provider}");

	Ok(parameter(&provider, "prompt"))
}

fn location(response: &Response) -> Result<Url> {
	response
		.headers()
		.get(LOCATION)
		.and_then(|location| location.to_str().ok())
		.ok_or_else(|| err!("no redirect: {}", response.status()))
		.and_then(|location| Url::parse(location).map_err(Into::into))
}

fn with_built_in_page(config: Config) -> Config {
	let mut config = with(config, "alpha", forwarding);

	config.authentication.oidc.native_auth = true;
	config.authentication.login.with_password = false;
	config
}

fn with(mut config: Config, key: &str, change: fn(&mut IdentityProvider)) -> Config {
	config
		.identity_provider
		.get_mut(key)
		.map(change)
		.expect("a configured provider");

	config
}

fn forwarding(provider: &mut IdentityProvider) { provider.forward_action_prompt = true; }

fn forwarding_default(provider: &mut IdentityProvider) {
	forwarding(provider);
	provider.default = true;
}

fn forwarding_closed(provider: &mut IdentityProvider) {
	forwarding(provider);
	provider.registration = false;
}
