use axum::{Json, extract::State, response::IntoResponse};
use serde::Serialize;
use tuwunel_core::Result;
use tuwunel_service::oauth::server::{KNOWN_GRANT_TYPES, KNOWN_RESPONSE_TYPES};

use super::{ACCOUNT_MANAGEMENT_ACTIONS_SUPPORTED, native::offers_registration};

#[derive(Debug, Serialize)]
struct ProviderMetadata {
	issuer: String,
	authorization_endpoint: String,
	token_endpoint: String,
	device_authorization_endpoint: Option<String>,
	registration_endpoint: Option<String>,
	revocation_endpoint: Option<String>,
	jwks_uri: String,
	userinfo_endpoint: Option<String>,
	account_management_uri: Option<String>,
	account_management_actions_supported: Option<Vec<String>>,
	response_types_supported: &'static [&'static str],
	response_modes_supported: Option<Vec<String>>,
	grant_types_supported: Option<&'static [&'static str]>,
	code_challenge_methods_supported: Option<Vec<String>>,
	token_endpoint_auth_methods_supported: Option<Vec<String>>,
	scopes_supported: Option<Vec<String>>,
	subject_types_supported: Option<Vec<String>>,
	id_token_signing_alg_values_supported: Option<Vec<String>>,
	prompt_values_supported: Option<Vec<String>>,
	claim_types_supported: Option<Vec<String>>,
	claims_supported: Option<Vec<String>>,
}

pub(crate) async fn openid_configuration_route(
	State(services): State<crate::State>,
) -> Result<impl IntoResponse> {
	let issuer = services.oauth.get_server()?.issuer_url()?;
	let base = issuer.trim_end_matches('/').to_owned();

	// MSC2964: advertise `create` when a client can act on it, either via
	// native auth serving local registration or an upstream provider configured
	// to forward registration prompts.
	let native_registration =
		services.config.authentication.oidc.native_auth && offers_registration(&services).await;
	let provider_registration = services
		.oauth
		.providers
		.find_preferred_config(|p| p.registration && p.forward_action_prompt)
		.is_some();

	let prompt_values: Vec<String> = (native_registration || provider_registration)
		.then(|| "create".to_owned())
		.into_iter()
		.collect();

	Ok(Json(ProviderMetadata {
		issuer,

		authorization_endpoint: format!("{base}/_tuwunel/oidc/authorize"),

		registration_endpoint: Some(format!("{base}/_tuwunel/oidc/registration")),

		userinfo_endpoint: Some(format!("{base}/_tuwunel/oidc/userinfo")),

		token_endpoint: format!("{base}/_tuwunel/oidc/token"),

		device_authorization_endpoint: Some(format!("{base}/_tuwunel/oidc/device_authorization")),

		jwks_uri: format!("{base}/_tuwunel/oidc/jwks"),

		account_management_uri: Some(format!("{base}/_tuwunel/oidc/account")),

		revocation_endpoint: Some(format!("{base}/_tuwunel/oidc/revoke")),

		response_modes_supported: Some(vec!["query".to_owned(), "fragment".to_owned()]),

		response_types_supported: &KNOWN_RESPONSE_TYPES,

		code_challenge_methods_supported: Some(vec!["S256".to_owned()]),

		id_token_signing_alg_values_supported: Some(vec!["ES256".to_owned()]),

		prompt_values_supported: Some(prompt_values),

		subject_types_supported: Some(vec!["public".to_owned()]),

		claim_types_supported: Some(vec!["normal".to_owned()]),

		grant_types_supported: Some(&KNOWN_GRANT_TYPES),

		token_endpoint_auth_methods_supported: Some(vec![
			"none".to_owned(),
			"client_secret_basic".to_owned(),
			"client_secret_post".to_owned(),
		]),

		scopes_supported: Some(vec![
			"openid".to_owned(),
			"urn:matrix:client:api:*".to_owned(),
			"urn:matrix:org.matrix.msc2967.client:api:*".to_owned(),
			"urn:matrix:client:device:*".to_owned(),
			"urn:matrix:org.matrix.msc2967.client:device:*".to_owned(),
		]),

		account_management_actions_supported: Some(
			ACCOUNT_MANAGEMENT_ACTIONS_SUPPORTED
				.iter()
				.map(ToString::to_string)
				.collect(),
		),

		claims_supported: Some(vec![
			"iss".to_owned(),
			"sub".to_owned(),
			"aud".to_owned(),
			"exp".to_owned(),
			"iat".to_owned(),
			"nonce".to_owned(),
		]),
	}))
}
