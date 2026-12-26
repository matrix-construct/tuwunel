use reqwest::{Response, StatusCode};
use serde_json::Value;
use tuwunel_core::Result;

use super::{API, Site, parameter, request, return_link};

const OLD_API: &str = "urn:matrix:org.matrix.msc2967.client:api:*";
const DEVICE: &str = "urn:matrix:client:device:NARROWDEV1";
const REFUSED: [&str; 5] =
	["", "openid", DEVICE, "urn:matrix:client:api:read:*", "urn:matrix:client:api:"];

/// A sign-in that does not ask for the whole Client-Server API is refused at
/// its first step.
///
/// A device grant made here directly stands for one that began before an update,
/// which is refused at its last step.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn scope(site: &Site<'_>) -> Result {
	let client_id = site.register_app().await?;
	let oidc = site.services.oauth.get_server()?;

	for scope in REFUSED {
		let response = asked(site, &client_id, scope).await?;

		let link = return_link(scope, response, StatusCode::BAD_REQUEST)
			.await?
			.unwrap_or_else(|| panic!("{scope}: no link back"));

		assert_eq!(parameter(&link, "error").as_deref(), Some("invalid_scope"), "{scope}");

		let form = [("client_id", client_id.as_str()), ("scope", scope)];
		let device = site.post("device_authorization", &form).await?;
		let grant = oidc.create_device_grant(&client_id, scope);

		for response in [device, site.approved(&grant).await?] {
			assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{scope}");

			let body: Value = response.json().await?;

			assert_eq!(body["error"], "invalid_scope", "{scope}");
		}
	}

	let mixed = format!("openid {OLD_API} urn:synapse:admin:* urn:mas:admin {DEVICE}");

	for (scope, granted) in [
		(API, API.to_owned()),
		(OLD_API, OLD_API.to_owned()),
		(mixed.as_str(), format!("openid {OLD_API} {DEVICE}")),
	] {
		let response = asked(site, &client_id, scope).await?;

		assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT, "{scope}");

		let grant = oidc.create_device_grant(&client_id, scope);
		let tokens: Value = site.approved(&grant).await?.json().await?;
		let echoed = tokens["scope"].as_str().unwrap_or_default();

		assert!(echoed.starts_with(&granted), "{scope}: {tokens}");
	}

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn asked(site: &Site<'_>, client_id: &str, scope: &str) -> Result<Response> {
	let query: Vec<_> = request(client_id)
		.into_iter()
		.filter(|(key, _)| *key != "scope")
		.chain([("scope", scope)])
		.collect();

	site.get("authorize", &query).await
}
