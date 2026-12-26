use reqwest::{
	Response, StatusCode,
	header::{CACHE_CONTROL, PRAGMA},
};
use serde_json::{Value, json};
use tuwunel_core::{Result, err};
use tuwunel_service::{
	oauth::server::DEVICE_CODE_GRANT,
	users::{NewDevice, device::generate_refresh_token},
};

use super::Site;

// The case, the endpoint, its form and the expected error.
type Request<'a> = (&'a str, &'a str, &'a [(&'a str, &'a str)], &'a str);

/// The token, revocation and device endpoints name each fault by its own
/// OAuth code.
///
/// Each answer is JSON that no cache may keep. A revocation answers 200 whatever
/// it was told about the token, and must then have ended the session.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn errors(site: &Site<'_>) -> Result {
	bodies_that_are_no_form(site).await?;
	missing_parameters(site).await?;
	refused_grants(site).await?;
	unknown_hint_still_revokes(site).await?;
	a_spent_token_revokes_in_its_grace_window(site).await?;
	an_unread_token_is_not_reported_revoked(site).await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn bodies_that_are_no_form(site: &Site<'_>) -> Result {
	for endpoint in ["token", "revoke", "device_authorization"] {
		let response = site
			.client
			.post(format!("{}/_tuwunel/oidc/{endpoint}", site.base))
			.json(&json!({ "token": "none" }))
			.send()
			.await?;

		assert_error(endpoint, response, "invalid_request").await?;
	}

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn missing_parameters(site: &Site<'_>) -> Result {
	let device_scopes = "urn:matrix:client:device:A urn:matrix:client:device:B";
	let client_id = site.register_app().await?;
	let requests: [Request<'_>; 6] = [
		("no grant type", "token", &[("code", "none")], "invalid_request"),
		("no code", "token", &[("grant_type", "authorization_code")], "invalid_request"),
		(
			"no refresh token",
			"token",
			&[("grant_type", "refresh_token")],
			"invalid_request",
		),
		(
			"no device code",
			"token",
			&[("grant_type", DEVICE_CODE_GRANT)],
			"invalid_request",
		),
		("no token", "revoke", &[("client_id", "none")], "invalid_request"),
		(
			"two devices",
			"device_authorization",
			&[("client_id", &client_id), ("scope", device_scopes)],
			"invalid_scope",
		),
	];

	for (name, endpoint, form, code) in requests {
		assert_error(name, site.post(endpoint, form).await?, code).await?;
	}

	let grant = site
		.services
		.oauth
		.get_server()?
		.create_device_grant(&client_id, device_scopes);

	assert_error("two devices at the token", site.approved(&grant).await?, "invalid_scope").await
}

// A client ends its session on `invalid_grant`, so a dead refresh token must keep that code.
#[tracing::instrument(level = "debug", skip_all)]
async fn refused_grants(site: &Site<'_>) -> Result {
	let refresh = [("grant_type", "refresh_token"), ("refresh_token", "refresh_none")];

	assert_error("dead refresh token", site.post("token", &refresh).await?, "invalid_grant")
		.await?;

	let code = [
		("grant_type", "authorization_code"),
		("code", "none"),
		("redirect_uri", "none"),
		("client_id", "none"),
	];

	assert_error("dead code", site.post("token", &code).await?, "invalid_grant").await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn unknown_hint_still_revokes(site: &Site<'_>) -> Result {
	let (access_token, refresh_token) = session(site).await?;
	let form = [("token", access_token.as_str()), ("token_type_hint", "nonsense")];
	let response = site.post("revoke", &form).await?;

	assert_eq!(response.status(), StatusCode::OK);
	assert_ended(site, [&access_token, &refresh_token]).await;

	Ok(())
}

// A refresh token just exchanged still works for a moment, so revoking it ends the session.
#[tracing::instrument(level = "debug", skip_all)]
async fn a_spent_token_revokes_in_its_grace_window(site: &Site<'_>) -> Result {
	let (_, spent) = session(site).await?;
	let refresh = [("grant_type", "refresh_token"), ("refresh_token", spent.as_str())];
	let tokens: Value = site.post("token", &refresh).await?.json().await?;
	let token = |name: &str| {
		tokens[name]
			.as_str()
			.map(ToOwned::to_owned)
			.ok_or_else(|| err!("no {name}: {tokens}"))
	};

	let (access_token, current) = (token("access_token")?, token("refresh_token")?);
	let response = site.post("revoke", &[("token", &spent)]).await?;

	assert_eq!(response.status(), StatusCode::OK);
	assert_ended(site, [&access_token, &current]).await;

	Ok(())
}

// A row that does not decode stands for any failed read.
#[tracing::instrument(level = "debug", skip_all)]
async fn an_unread_token_is_not_reported_revoked(site: &Site<'_>) -> Result {
	site.services.db["token_userdeviceid"].insert("unreadable-token", "unreadable");

	let response = site
		.post("revoke", &[("token", "unreadable-token")])
		.await?;

	assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);

	let body: Value = response.json().await?;

	assert_eq!(body["error"], "server_error", "{body}");

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn session(site: &Site<'_>) -> Result<(String, String)> {
	let users = &site.services.users;
	let refresh_token = generate_refresh_token();
	let (access_token, expires_in) = users.generate_access_token(true);
	let device = NewDevice {
		access_token: Some(&access_token),
		expires_in,
		refresh_token: Some(&refresh_token),
		..Default::default()
	};

	users.create_device(&site.user, device).await?;

	Ok((access_token, refresh_token))
}

#[tracing::instrument(level = "debug", skip_all)]
async fn assert_ended(site: &Site<'_>, tokens: [&str; 2]) {
	for token in tokens {
		site.services
			.users
			.find_from_token(token)
			.await
			.expect_err("a revoked session's token");
	}
}

#[tracing::instrument(level = "debug", skip_all)]
async fn assert_error(name: &str, response: Response, code: &str) -> Result {
	assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{name}");
	assert_eq!(response.headers()[CACHE_CONTROL], "no-store", "{name}");
	assert_eq!(response.headers()[PRAGMA], "no-cache", "{name}");

	let body: Value = response.json().await?;

	assert_eq!(body["error"], code, "{name}: {body}");

	Ok(())
}
