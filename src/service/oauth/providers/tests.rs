use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD as b64};
use serde_json::json;
use tuwunel_core::{
	Result, config::Figment, result::NotFound, utils::hash::sha256::hash as sha256,
};

use super::Provider;
use crate::test_utils::{Fixture, fixture};

/// A provider's client ID, brand and configured issuer.
///
/// Without an issuer the brand's own applies.
type Row<'a> = (&'a str, &'a str, Option<&'a str>);

/// A provider is found by its client ID first, then by a brand no other
/// configured provider shares.
///
/// Which providers were asked for before makes no difference.
#[tokio::test]
async fn a_brand_resolves_among_configured_providers() -> Result {
	let issuer = Some("https://idp.example");
	let rows = [
		("staff", "staffing", issuer),
		("partner", "staff", issuer),
		("crew", "crewing", issuer),
		("guest", "crew", issuer),
		("first", "shared", issuer),
		("second", "shared", issuer),
	];

	let Some(fixture) = with_providers(rows).await? else {
		return Ok(());
	};

	let providers = &fixture.services.oauth.providers;
	let found = async |id| {
		providers
			.get(id)
			.await
			.map(|provider| provider.client_id)
	};

	assert_eq!(found("partner").await?, "partner");
	assert_eq!(found("staff").await?, "staff", "after the provider of that brand");

	assert_eq!(found("crew").await?, "crew");
	assert_eq!(found("guest").await?, "guest");
	assert_eq!(found("crew").await?, "crew", "before the provider of that brand");

	assert_eq!(found("first").await?, "first");
	assert!(found("shared").await.is_not_found(), "a brand two providers share");

	assert_eq!(found("staffing").await?, "staff", "a brand one provider has");

	Ok(())
}

/// A provider listed under a digest is found by it, by its client ID and by its
/// brand.
///
/// A client ID that reads like another provider's digest wins over it, as one
/// that reads like a brand does.
#[tokio::test]
async fn a_published_id_resolves_after_client_ids() -> Result {
	let issuer = Some("https://idp.example");
	let digest = |id: &str| b64.encode(sha256(id.as_bytes()));
	let [staff, taken] = [digest("staff:1@idp"), digest("taken/idp")];
	let configured = [
		("staff:1@idp", "staffing", issuer),
		("taken/idp", "taking", issuer),
		(&taken, "claiming", issuer),
		("branded", &staff, issuer),
	];

	let Some(fixture) = with_providers(configured).await? else {
		return Ok(());
	};

	let providers = &fixture.services.oauth.providers;
	let found = |id| providers.find_config(id).map(Provider::id);

	assert_eq!(found(&staff)?, "staff:1@idp", "its published ID, which is also a brand");
	assert_eq!(found("staff:1@idp")?, "staff:1@idp", "its client ID");
	assert_eq!(found("staffing")?, "staff:1@idp", "its brand");
	assert_eq!(found(&taken)?, taken, "a client ID before a published one");
	assert!(found(&digest("unknown")).is_err(), "no such provider");

	Ok(())
}

/// Only a provider on github.com reads its users from GitHub's API.
///
/// Another host under the brand is asked itself, so access tokens stay with the
/// host that issued them.
#[tokio::test]
async fn github_api_answers_only_github_com() -> Result {
	let rows = [
		("implied", "github", None),
		("named", "github", Some("https://github.com/login/oauth")),
		("private", "github", Some("https://ghe.example/login/oauth")),
	];

	let Some(fixture) = with_providers(rows).await? else {
		return Ok(());
	};

	let providers = &fixture.services.oauth.providers;
	let endpoints = async |id| {
		providers.get(id).await.map(|provider| {
			[provider.userinfo_url, provider.token_url]
				.map(|url| url.expect("configured endpoint").to_string())
		})
	};

	let public = ["https://api.github.com/user", "https://github.com/login/oauth/access_token"];

	let private = [
		"https://ghe.example/login/oauth/userinfo",
		"https://ghe.example/login/oauth/access_token",
	];

	assert_eq!(endpoints("implied").await?, public, "no issuer configured");
	assert_eq!(endpoints("named").await?, public, "github.com configured");
	assert_eq!(endpoints("private").await?, private, "another host configured");

	Ok(())
}

/// The issuer of a provider already chosen is found by its client ID alone.
///
/// The provider here is no longer configured, and its client ID is another
/// one's brand, by which `get` would find that one.
#[tokio::test]
async fn an_issuer_is_never_found_by_brand() -> Result {
	let rows = [("staff", "staffing", Some("https://idp.example"))];
	let Some(fixture) = with_providers(rows).await? else {
		return Ok(());
	};

	let providers = &fixture.services.oauth.providers;
	let staff = providers.get("staffing").await?;
	let removed = Provider {
		client_id: "staffing".to_owned(),
		..staff.clone()
	};

	assert_eq!(providers.published_issuer(&staff).await?, None, "discovery is off");
	assert!(
		providers
			.published_issuer(&removed)
			.await
			.is_not_found()
	);

	Ok(())
}

/// Builds services with a provider for each row.
///
/// Discovery is turned off, so configuring a provider sends no request and every
/// endpoint is its default.
async fn with_providers<'a, Rows>(rows: Rows) -> Result<Option<Fixture>>
where
	Rows: IntoIterator<Item = Row<'a>>,
{
	let config = rows
		.into_iter()
		.fold(Figment::new(), with_provider);

	fixture(config).await
}

fn with_provider(config: Figment, (id, brand, issuer_url): Row<'_>) -> Figment {
	let provider = json!({
		"client_id": id,
		"client_secret": "test-secret",
		"brand": brand,
		"issuer_url": issuer_url,
		"discovery": false,
	});

	config.merge((format!("identity_provider.{id}"), provider))
}
