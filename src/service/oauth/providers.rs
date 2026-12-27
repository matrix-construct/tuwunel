#[cfg(test)]
mod tests;

use std::collections::BTreeMap;

use futures::FutureExt;
use serde_json::{Map as JsonObject, Value as JsonValue};
use tokio::sync::RwLock;
pub use tuwunel_core::config::IdentityProvider as Provider;
use tuwunel_core::{
	Err, Error, Result, config::SSO_CALLBACK_PATH, debug, debug::INFO_SPAN_LEVEL, err, implement,
	itertools::Itertools, smallstr::SmallString,
};
use url::Url;

use crate::{SelfServices, client::read_response_capped};

/// Discovered providers
#[derive(Default)]
pub struct Providers {
	services: SelfServices,
	providers: RwLock<BTreeMap<ProviderId, Configured>>,
}

/// A provider as reconciled with its discovery document.
///
/// It is cached at the first use of the provider and kept until a configuration
/// reload.
#[derive(Debug)]
struct Configured {
	provider: Provider,

	/// The issuer exactly as the document publishes it, which is absent only
	/// with discovery turned off.
	issuer: Option<PublishedIssuer>,
}

/// An issuer as its provider spells it, inline when it is as short as most are.
///
/// Only the ID token check reads it, so it stays text and is never parsed.
type PublishedIssuer = SmallString<[u8; 48]>;

/// Identity Provider ID
pub type ProviderId = String;

/// A provider's discovery document.
type Discovery = JsonObject<String, JsonValue>;

#[implement(Providers)]
pub(super) fn build(args: &crate::Args<'_>) -> Self {
	Self {
		services: args.services.clone(),
		..Default::default()
	}
}

/// Get the Provider configuration after any discovery and adjustments
/// made on top of the admin's configuration.
///
/// `find_config` documents how `id` resolves. This incurs network-based
/// discovery on the first call for a provider since startup or the last reload,
/// but later calls respond from a cache keyed by its client ID.
#[implement(Providers)]
#[tracing::instrument(level = "debug", skip(self))]
pub async fn get(&self, id: &str) -> Result<Provider> {
	let client_id = self.find_config(id)?.id().to_owned();

	self.configured(&client_id, |configured| configured.provider.clone())
		.await
}

/// Get the issuer the provider's discovery document publishes, spelled as it is
/// there.
///
/// `None` means discovery is turned off for the provider.
#[implement(Providers)]
pub(super) async fn published_issuer(
	&self,
	provider: &Provider,
) -> Result<Option<PublishedIssuer>> {
	self.configured(provider.id(), |configured| configured.issuer.clone())
		.await
}

/// Read from the configured provider with this client ID, configuring it when it
/// is not cached.
///
/// `read` borrows the cached provider, so a caller clones only what it needs.
/// The write lock is held from the config lookup to the insert, so a provider
/// read from the previous config is cached before [`Providers::clear`] runs.
#[implement(Providers)]
async fn configured<T, Read>(&self, client_id: &str, read: Read) -> Result<T>
where
	Read: Fn(&Configured) -> T + Send,
{
	if let Some(configured) = self.providers.read().await.get(client_id) {
		return Ok(read(configured));
	}

	let mut providers = self.providers.write().await;

	if let Some(configured) = providers.get(client_id) {
		return Ok(read(configured));
	}

	let config = self
		.find_client(client_id)
		.cloned()
		.ok_or_else(unrecognized)?;

	let configured = self
		.configure(config)
		.boxed() // cold arm
		.await?;

	let value = read(&configured);

	debug!(?client_id, ?configured);
	_ = providers.insert(client_id.to_owned(), configured);

	Ok(value)
}

/// Forget every provider's reconciled configuration.
///
/// Each is configured and discovered again at its next use. A config reload
/// calls this once the new config is published, so none outlives its edit.
#[implement(Providers)]
#[tracing::instrument(level = "debug", skip_all)]
pub async fn clear(&self) { self.providers.write().await.clear(); }

/// Clone the admin-configured Provider matching `id`.
///
/// It predates reconciliation with well-known discovery and follows a config
/// reload; `find_config` documents how `id` resolves.
#[implement(Providers)]
pub fn get_config(&self, id: &str) -> Result<Provider> { self.find_config(id).cloned() }

/// Borrow the admin-configured Provider matching `id`.
///
/// A provider whose client_id matches wins, then one whose published ID does;
/// otherwise `id` is taken as a brand, which resolves only when exactly one
/// provider carries it. Anything else is `NotFound`, and a caller that only
/// reads a field avoids cloning the whole configuration.
#[implement(Providers)]
pub fn find_config(&self, id: &str) -> Result<&Provider> {
	let providers = &self.services.config.identity_provider;

	self.find_client(id)
		.or_else(|| {
			providers
				.values()
				.find(|config| config.published_id().eq(id))
		})
		.or_else(|| {
			providers
				.values()
				.filter(|config| config.brand.eq_ignore_ascii_case(id))
				.exactly_one()
				.ok()
		})
		.ok_or_else(unrecognized)
}

/// Borrow the admin-configured Provider with this client ID, never by brand.
///
/// A provider already chosen is looked up again this way, so that a reload in
/// between cannot put another one in its place.
#[implement(Providers)]
pub fn find_client(&self, client_id: &str) -> Option<&Provider> {
	self.services
		.config
		.identity_provider
		.values()
		.find(|config| config.id() == client_id)
}

fn unrecognized() -> Error { err!(Request(NotFound("Unrecognized Identity Provider"))) }

/// Get the ID of the provider considered "default" as selected by the admin or
/// by fallback.
#[implement(Providers)]
pub fn get_default_id(&self) -> Option<String> {
	self.find_default_config()
		.map(Provider::id)
		.map(ToOwned::to_owned)
}

/// Borrow the admin-configured Provider preferred among those `admit` accepts.
///
/// The provider `find_default_config` selects wins when accepted; otherwise the
/// first accepted one in configured order stands in.
#[implement(Providers)]
pub fn find_preferred_config<Admit>(&self, admit: Admit) -> Option<&Provider>
where
	Admit: Fn(&Provider) -> bool,
{
	let providers = &self.services.config.identity_provider;

	self.find_default_config()
		.filter(|provider| admit(provider))
		.or_else(|| {
			providers
				.values()
				.find(|provider| admit(provider))
		})
}

/// Borrow the admin-configured Provider considered "default".
///
/// The provider marked `default` wins; otherwise the first configured one
/// stands in, and `None` means no provider is configured.
#[implement(Providers)]
pub fn find_default_config(&self) -> Option<&Provider> {
	let providers = &self.services.config.identity_provider;

	providers
		.values()
		.find(|idp| idp.default)
		.or_else(|| providers.values().next())
}

/// Configure an identity provider; takes the admin-configured instance from the
/// server's config, queries the provider for discovery, and then returns an
/// updated config based on the proper reconciliation. This final config is then
/// cached in memory to avoid repeating this process until a config reload.
#[implement(Providers)]
#[tracing::instrument(
	level = INFO_SPAN_LEVEL,
	ret(level = "debug"),
	skip(self),
)]
async fn configure(&self, provider: Provider) -> Result<Configured> {
	let provider = with_defaults(provider)?;
	let discovery = self.discovered(&provider).await?;
	let issuer = document_issuer(&discovery).map(PublishedIssuer::from);
	let provider = self.reconcile(provider, &discovery)?;

	Ok(Configured { provider, issuer })
}

/// Fill in what a brand leaves unsaid before discovery.
///
/// The issuer comes first because the discovery document is found under it.
fn with_defaults(mut provider: Provider) -> Result<Provider> {
	_ = provider
		.name
		.get_or_insert_with(|| provider.brand.clone());

	if provider.issuer_url.is_none() {
		_ = provider
			.issuer_url
			.replace(match provider.brand.as_str() {
				| "github" => "https://github.com/login/oauth".try_into()?,
				| "gitlab" => "https://gitlab.com".try_into()?,
				| "google" => "https://accounts.google.com".try_into()?,
				| _ => return Err!(Config("issuer_url", "Required for this provider.")),
			});
	}

	// MAS rejects `profile`; its userinfo returns only `sub` and `username`.
	if provider.scope.is_empty() && provider.brand == "mas" {
		provider.scope = ["openid".to_owned()].into();
	}

	Ok(provider)
}

/// The discovery document a provider's endpoints are read from.
///
/// With discovery turned off this is empty, so every endpoint comes from its
/// configured override or its default, which is a path under the issuer except
/// for public GitHub's userinfo.
#[implement(Providers)]
async fn discovered(&self, provider: &Provider) -> Result<Discovery> {
	if !provider.discovery {
		return Ok(Discovery::new());
	}

	self.discover(provider)
		.await
		.and_then(|response| match response {
			| JsonValue::Object(discovery) => Ok(discovery),
			| _ => Err!(Request(NotJson("Expecting JSON object for discovery response"))),
		})
		.and_then(|discovery| check_issuer(discovery, provider))
}

/// Send a network request to a provider at the computed location of the
/// `.well-known/openid-configuration`, returning the configuration.
#[implement(Providers)]
#[tracing::instrument(level = "debug", ret(level = "trace"), skip(self))]
pub async fn discover(&self, provider: &Provider) -> Result<JsonValue> {
	let limit = self
		.services
		.config
		.network
		.http
		.max_response_size;

	let response = self
		.services
		.client
		.oauth
		.get(discovery_url(provider)?)
		.send()
		.await?
		.error_for_status()?;

	let body = read_response_capped(response, limit).await?;

	serde_json::from_slice(&body).map_err(Into::into)
}

/// Compute the location of the `/.well-known/openid-configuration` based on the
/// local provider config.
fn discovery_url(provider: &Provider) -> Result<Url> {
	let default_url = provider
		.discovery
		.then(|| make_url(provider, ".well-known/openid-configuration"))
		.transpose()?;

	let Some(url) = provider
		.discovery_url
		.clone()
		.filter(|_| provider.discovery)
		.or(default_url)
	else {
		return Err!(Config(
			"discovery_url",
			"Failed to determine URL for discovery of provider {}",
			provider.id()
		));
	};

	Ok(url)
}

/// Validate that the locally configured `issuer_url` matches the issuer claimed
/// in any response. todo: cryptographic validation is not yet implemented here.
fn check_issuer(discovery: Discovery, provider: &Provider) -> Result<Discovery> {
	let expected = configured_issuer(provider);
	let responded = document_issuer(&discovery).map(trim_issuer);

	if expected != responded {
		return Err!(Request(Unauthorized(
			"Configured issuer_url {expected:?} does not match discovered {responded:?}",
		)));
	}

	Ok(discovery)
}

fn document_issuer(discovery: &Discovery) -> Option<&str> {
	discovery
		.get("issuer")
		.and_then(JsonValue::as_str)
}

/// Fill in each endpoint the configuration leaves out, from the discovery
/// document or its default.
///
/// A configured endpoint wins over the document's, so an operator can correct a
/// provider that publishes a wrong one.
#[implement(Providers)]
fn reconcile(&self, mut provider: Provider, discovery: &Discovery) -> Result<Provider> {
	if provider.authorization_url.is_none() {
		discovery
			.get("authorization_endpoint")
			.and_then(JsonValue::as_str)
			.map(Url::parse)
			.transpose()?
			.or_else(|| make_url(&provider, "authorize").ok())
			.map(|url| provider.authorization_url.replace(url));
	}

	if provider.revocation_url.is_none() {
		discovery
			.get("revocation_endpoint")
			.and_then(JsonValue::as_str)
			.map(Url::parse)
			.transpose()?
			.or_else(|| make_url(&provider, "revocation").ok())
			.map(|url| provider.revocation_url.replace(url));
	}

	if provider.introspection_url.is_none() {
		discovery
			.get("introspection_endpoint")
			.and_then(JsonValue::as_str)
			.map(Url::parse)
			.transpose()?
			.or_else(|| make_url(&provider, "introspection").ok())
			.map(|url| provider.introspection_url.replace(url));
	}

	if provider.userinfo_url.is_none() {
		discovery
			.get("userinfo_endpoint")
			.and_then(JsonValue::as_str)
			.map(Url::parse)
			.transpose()?
			.or_else(|| default_userinfo_url(&provider))
			.map(|url| provider.userinfo_url.replace(url));
	}

	if provider.token_url.is_none() {
		discovery
			.get("token_endpoint")
			.and_then(JsonValue::as_str)
			.map(Url::parse)
			.transpose()?
			.or_else(|| {
				let path = if provider.brand == "github" {
					"access_token"
				} else {
					"token"
				};

				make_url(&provider, path).ok()
			})
			.map(|url| provider.token_url.replace(url));
	}

	if provider.callback_url.is_none()
		&& let Some(server_url) = self.services.config.well_known.client.as_ref()
	{
		let callback_path = format!("{SSO_CALLBACK_PATH}/{}", provider.client_id);

		provider.callback_url = Some(server_url.join(&callback_path)?);
	}

	Ok(provider)
}

/// The userinfo endpoint of a provider that names none.
///
/// GitHub's API has a host of its own, which answers only for github.com. Any
/// other issuer under that brand is asked at its own path, as every other brand
/// is.
fn default_userinfo_url(provider: &Provider) -> Option<Url> {
	match provider.brand.as_str() {
		| "github" if is_public_github(provider) => "https://api.github.com/user".try_into().ok(),
		| _ => make_url(provider, "userinfo").ok(),
	}
}

fn is_public_github(provider: &Provider) -> bool {
	provider
		.issuer_url
		.as_ref()
		.and_then(Url::host_str)
		.is_some_and(|host| host == "github.com")
}

/// The issuer a provider is configured with, its trailing slash trimmed for
/// comparison.
pub(super) fn configured_issuer(provider: &Provider) -> Option<&str> {
	provider
		.issuer_url
		.as_ref()
		.map(Url::as_str)
		.map(trim_issuer)
}

/// An issuer with its trailing slash removed.
///
/// `Url` adds one to an empty path and a provider may publish its issuer
/// either way, so both sides of a comparison drop it.
pub(super) fn trim_issuer(issuer: &str) -> &str { issuer.trim_end_matches('/') }

/// Generate a full URL for a request to the idp based on the idp's derived
/// configuration.
fn make_url(provider: &Provider, path: &str) -> Result<Url> {
	let mut suffix = provider.base_path.clone().unwrap_or_default();

	suffix.push_str(path);
	let issuer = provider.issuer_url.as_ref().ok_or_else(|| {
		let id = &provider.client_id;
		err!(Config("issuer_url", "Provider {id:?} required field"))
	})?;
	let issuer_path = issuer.path();

	if issuer_path.ends_with('/') {
		Ok(issuer.join(suffix.as_str())?)
	} else {
		let mut url = issuer.to_owned();
		url.set_path(&format!("{issuer_path}/"));
		Ok(url.join(&suffix)?)
	}
}
