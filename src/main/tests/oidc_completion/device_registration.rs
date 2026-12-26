use reqwest::{Client, Response, StatusCode};
use serde_json::{Value, json};
use tuwunel_core::Result;
use tuwunel_service::oauth::server::DEVICE_CODE_GRANT;

/// Registers a device client without the authorization code grant or a
/// redirect URI.
///
/// The registration allowlist judges only the redirect URIs a client registers,
/// so it admits this client, which can then start a device sign-in. The
/// authorization endpoint refuses it every redirect target, since it registered
/// none, and a client naming the code grant still needs one.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn device_registration(client: &Client, base: &str) -> Result {
	let body = json!({
		"client_name": "Device only",
		"grant_types": [DEVICE_CODE_GRANT, "refresh_token"],
	});

	let response = register(client, base, &body).await?;

	assert_eq!(response.status(), StatusCode::CREATED);

	let registration: Value = response.json().await?;
	let client_id = registration["client_id"]
		.as_str()
		.expect("registered client_id");

	assert_eq!(registration["redirect_uris"], json!([]));
	assert_eq!(registration["response_types"], json!([]));
	assert_eq!(registration["grant_types"], json!(["refresh_token", DEVICE_CODE_GRANT]));

	let device = client
		.post(format!("{base}/_tuwunel/oidc/device_authorization"))
		.form(&[("client_id", client_id), ("scope", "urn:matrix:client:api:*")])
		.send()
		.await?;

	assert_eq!(device.status(), StatusCode::OK);

	for redirect in ["https://trusted.example/device", "http://127.0.0.1/device"] {
		let authorize = client
			.get(format!("{base}/_tuwunel/oidc/authorize"))
			.query(&[
				("client_id", client_id),
				("redirect_uri", redirect),
				("response_type", "code"),
				("scope", "urn:matrix:client:api:*"),
			])
			.send()
			.await?;

		assert_eq!(authorize.status(), StatusCode::BAD_REQUEST);
		assert!(!authorize.headers().contains_key("location"));

		let refusal = authorize.text().await?;

		assert!(refusal.contains("redirect_uri not registered for this client"), "{refusal}");
		assert!(!refusal.contains(redirect), "{refusal}");
	}

	let response = register(client, base, &json!({ "client_name": "No redirect" })).await?;

	assert_eq!(response.status(), StatusCode::BAD_REQUEST);

	let error: Value = response.json().await?;

	assert_eq!(error["error"], "invalid_redirect_uri");

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn register(client: &Client, base: &str, body: &Value) -> Result<Response> {
	client
		.post(format!("{base}/_tuwunel/oidc/registration"))
		.json(body)
		.send()
		.await
		.map_err(Into::into)
}
