//! Client registration refuses in the form RFC 7591 defines.
//!
//! Malformed, unsupported and oversized bodies return `invalid_client_metadata`.
//! A missing initial access token is refused before the body is judged.

#![cfg(test)]
#![cfg(feature = "oidc")]

#[expect(
	dead_code,
	reason = "Only listener readiness is shared with the client API harness."
)]
mod client;

#[path = "fixture/config.rs"]
mod config;
mod fixture;

use reqwest::{Response, StatusCode, header::CONTENT_TYPE};
use serde_json::{Value, json};
use tuwunel_core::Result;
use tuwunel_service::Services;

use self::{config::amend, fixture::boot};

const OPTIONS: [&str; 5] = [
	"logging.enable=false",
	"well_known.client=\"https://localhost\"",
	"authentication.oidc.native_auth=true",
	"authentication.oidc.rc_per_second=0",
	"authentication.oidc.registration_allowed_redirect_hosts=[\"app.example\"]",
];

const JSON: Option<&str> = Some("application/json");

#[test]
fn oidc_registration() -> Result { boot("oidc-registration", OPTIONS, exercise) }

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	let listed = metadata("app.example");
	let accepted = listed.as_str();
	let long = json!({
		"client_name": "a".repeat(5000),
		"redirect_uris": ["https://app.example/callback"],
	});

	for (case, content_type, body) in [
		("broken JSON", JSON, "{"),
		("no body", JSON, ""),
		("an array", JSON, "[]"),
		("a wrong type", JSON, r#"{"redirect_uris": "café"}"#),
		("no content type", None, accepted),
		("another content type", Some("text/plain"), accepted),
		("over the size limit", JSON, long.to_string().as_str()),
	] {
		let response = register(services, base, content_type, body).await?;

		refused(response, "invalid_client_metadata", case).await?;
	}

	let response = register(services, base, JSON, &metadata("other.example")).await?;

	refused(response, "invalid_redirect_uri", "a redirect off the allowlist").await?;

	let response = register(services, base, JSON, accepted).await?;

	assert_eq!(response.status(), StatusCode::CREATED);

	amend(services, |mut config| {
		config
			.authentication
			.oidc
			.registration_access_token = "initial-access-token".to_owned();

		config
	})?;

	let response = register(services, base, JSON, "{").await?;

	assert_eq!(response.status(), StatusCode::FORBIDDEN, "the token comes first");

	Ok(())
}

/// The metadata matrix-js-sdk registers with, for a client at one host.
///
/// Every address in it shares the host, so only the allowlist can tell two of
/// them apart.
fn metadata(host: &str) -> String {
	let metadata = json!({
		"client_name": "Example",
		"client_uri": format!("https://{host}/"),
		"response_types": ["code"],
		"grant_types": ["authorization_code", "refresh_token"],
		"redirect_uris": [format!("https://{host}/callback")],
		"id_token_signed_response_alg": "RS256",
		"token_endpoint_auth_method": "none",
		"application_type": "web",
		"contacts": [format!("help@{host}")],
		"policy_uri": format!("https://{host}/privacy"),
	});

	metadata.to_string()
}

#[tracing::instrument(level = "debug", skip_all)]
async fn register(
	services: &Services,
	base: &str,
	content_type: Option<&str>,
	body: &str,
) -> Result<Response> {
	let request = services
		.client
		.clients
		.default
		.post(format!("{base}/_tuwunel/oidc/registration"))
		.body(body.to_owned());

	content_type
		.into_iter()
		.fold(request, |request, content_type| request.header(CONTENT_TYPE, content_type))
		.send()
		.await
		.map_err(Into::into)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn refused(response: Response, code: &str, case: &str) -> Result {
	let status = response.status();
	let text = response.text().await?;

	assert_eq!(status, StatusCode::BAD_REQUEST, "{case}: {text}");

	let error: Value = serde_json::from_str(&text)?;

	assert_eq!(error["error"], code, "{case}: {error}");

	let description = error["error_description"]
		.as_str()
		.unwrap_or_default();

	assert!(!description.is_empty() && description.is_ascii(), "{case}: {error}");

	Ok(())
}
