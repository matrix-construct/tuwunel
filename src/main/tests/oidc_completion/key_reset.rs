use reqwest::{Client, Error as ReqwestError, Response, StatusCode};
use serde_json::{Value, from_value, json};
use tuwunel_core::{
	Result,
	ruma::{OwnedDeviceId, UserId},
};
use tuwunel_service::{Services, users::NewDevice};

use super::{
	PASSWORD, USERNAME, amend, approve, client::register_account, cross_signing::signing_keys,
	exchange, location, login, parameter, post_form, restore, session_selection::hidden_fields,
};

const REDIRECT: &str = "https://trusted.example/key-reset";
const RESET: &str = "org.matrix.cross_signing_reset";
const SITE: &str = "https://localhost";

/// A session from the built-in sign-in page confirms a key reset on the account
/// page.
///
/// Its upload asks for `m.oauth` alone and goes through once the user approved.
/// Other endpoints go on asking for the password, and a session from `/login`
/// is no session of the OAuth API.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn key_reset(
	services: &Services,
	client: &Client,
	base: &str,
	user: &UserId,
) -> Result {
	let (token, device_id) = sign_in(services, client, base).await?;
	let upload = async |body: &Value| {
		client
			.post(format!("{base}/_matrix/client/v3/keys/device_signing/upload"))
			.bearer_auth(&token)
			.json(body)
			.send()
			.await
	};

	let first = upload(&signing_keys(user)?).await?;

	assert_eq!(first.status(), StatusCode::OK, "the first keys need no approval");

	let replacement = signing_keys(user)?;
	let challenge = challenge(upload(&replacement).await?).await?;
	let address = &challenge["params"]["m.oauth"]["url"];
	let session = &challenge["session"];
	let alone = json!({"auth": {"session": session}});
	let named = json!({"auth": {"type": "m.oauth", "session": session}});

	assert_eq!(challenge["flows"], json!([{"stages": ["m.oauth"]}]));
	assert_eq!(address, &json!(format!("{SITE}/_tuwunel/oidc/account?action={RESET}")));

	for unapproved in [&alone, &named] {
		assert_eq!(upload(unapproved).await?.status(), StatusCode::UNAUTHORIZED);
	}

	let deactivate = client
		.post(format!("{base}/_matrix/client/v3/account/deactivate"))
		.bearer_auth(&token)
		.json(&json!({}))
		.send()
		.await?;

	let asked: Value = deactivate.json().await?;

	assert_eq!(asked["flows"], json!([{"stages": ["m.login.password"]}]), "{asked}");
	assert_eq!(userinfo(client, base, &token).await?, StatusCode::OK);

	protected_is_refused(services, client, base, user, upload).await?;
	approve_reset(client, base).await?;
	assert_eq!(upload(&alone).await?.status(), StatusCode::OK);

	let master_key = services
		.users
		.get_master_key(user, &|_| true)
		.await?;

	let expected = &replacement["master_key"]["keys"];
	let stored: Value = master_key.deserialize_as_unchecked()?;

	assert_eq!(&stored["keys"], expected);
	services
		.users
		.remove_device(user, &device_id)
		.await;

	plain_session_has_no_userinfo(services, client, base).await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn sign_in(
	services: &Services,
	client: &Client,
	base: &str,
) -> Result<(String, OwnedDeviceId)> {
	let metadata = json!({"redirect_uris": [REDIRECT], "application_type": "web"});
	let registration = services
		.oauth
		.get_server()?
		.register_client(from_value(metadata)?)
		.await?;

	let client_id = &registration.client_id;
	let completion = login(client, base, client_id, REDIRECT, "query").await?;
	let page = approve(client, base, &completion, "approve")
		.await?
		.error_for_status()?
		.text()
		.await?;

	let code = page
		.split("code=")
		.nth(1)
		.and_then(|rest| rest.split(['&', '"']).next())
		.expect("an authorization code");

	let tokens: Value = exchange(client, base, client_id, REDIRECT, code)
		.await?
		.error_for_status()?
		.json()
		.await?;

	let token = tokens["access_token"]
		.as_str()
		.expect("an access token")
		.to_owned();

	let (_, device_id, _) = services.users.find_from_token(&token).await?;

	Ok((token, device_id))
}

#[tracing::instrument(level = "debug", skip_all)]
async fn challenge(response: Response) -> Result<Value> {
	assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

	response.json().await.map_err(Into::into)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn userinfo(client: &Client, base: &str, token: &str) -> Result<StatusCode> {
	client
		.get(format!("{base}/_tuwunel/oidc/userinfo"))
		.bearer_auth(token)
		.send()
		.await
		.map(|response| response.status())
		.map_err(Into::into)
}

/// The account page refuses a protected account, both before it asks for a
/// confirmation and when it gets one.
///
/// An approval given before the account was protected lets no upload through.
#[tracing::instrument(level = "debug", skip_all)]
async fn protected_is_refused<Upload>(
	services: &Services,
	client: &Client,
	base: &str,
	user: &UserId,
	upload: Upload,
) -> Result
where
	Upload: AsyncFn(&Value) -> Result<Response, ReqwestError>,
{
	let window = &services.db["oidccskeybypass_userid"];

	services
		.users
		.allow_cross_signing_replacement(user)?;

	let unprotected = amend(services, |mut config| {
		config.encryption.cross_signing_protected_users = vec![user.to_owned()];
		config
	})?;

	let refused = upload(&signing_keys(user)?).await?;

	assert_eq!(refused.status(), StatusCode::FORBIDDEN, "an upload approved before");
	window.remove(user);

	let (page, login_token) = open_reset_page(client, base).await?;
	let confirmation = [("action", RESET), ("loginToken", &login_token)];
	let confirmed = post_form(client, base, "account_callback", &confirmation).await?;

	assert_eq!(page.status(), StatusCode::FORBIDDEN, "the confirmation page");
	assert_eq!(confirmed.status(), StatusCode::FORBIDDEN, "the confirmation");

	let body = confirmed.text().await?;

	assert!(body.contains("protected by the server administrator"), "{body}");
	assert!(window.get(user).await.is_err(), "a refused approval was recorded");

	restore(services, &unprotected)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn approve_reset(client: &Client, base: &str) -> Result {
	let (page, _) = open_reset_page(client, base).await?;
	let page = page
		.error_for_status()
		.map_err(ReqwestError::without_url)?
		.text()
		.await
		.map_err(ReqwestError::without_url)?;

	let approved = post_form(client, base, "account_callback", &hidden_fields(&page))
		.await?
		.error_for_status()?
		.text()
		.await?;

	assert!(approved.contains("Cross-Signing Reset Approved"), "{approved}");
	assert!(approved.contains(r#"<script src="/_tuwunel/sso/complete.js"></script>"#));

	Ok(())
}

/// Signs in for a key reset and opens the page asking to confirm it.
///
/// The login token, which the page only looks at, comes back with it.
#[tracing::instrument(level = "debug", skip_all)]
async fn open_reset_page(client: &Client, base: &str) -> Result<(Response, String)> {
	let fields = [
		("action", RESET),
		("device_id", ""),
		("mode", "login"),
		("username", USERNAME),
		("password", PASSWORD),
	];

	let response = post_form(client, base, "native", &fields).await?;
	let callback = location(&response)?;
	let login_token = parameter(&callback, "loginToken");
	let page = client
		.get(format!("{base}{}", callback.path()))
		.query(&[("action", RESET), ("loginToken", &login_token)])
		.send()
		.await
		.map_err(ReqwestError::without_url)?;

	Ok((page, login_token))
}

#[tracing::instrument(level = "debug", skip_all)]
async fn plain_session_has_no_userinfo(
	services: &Services,
	client: &Client,
	base: &str,
) -> Result {
	let user = register_account(services, "keyresetplain", PASSWORD).await?;
	let token = "key-reset-access-token-of-a-plain-session";
	let device = NewDevice {
		access_token: Some(token),
		..Default::default()
	};

	services
		.users
		.create_device(&user, device)
		.await?;

	assert_eq!(userinfo(client, base, token).await?, StatusCode::UNAUTHORIZED);

	Ok(())
}
