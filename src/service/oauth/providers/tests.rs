use serde_json::json;
use tuwunel_core::{Result, config::Figment, result::NotFound};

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
