use std::time::SystemTime;

use futures::{StreamExt, TryStreamExt};
use reqwest::{Error as ReqwestError, Method, StatusCode};
use serde_json::{Value, json};
use tuwunel_core::{
	Err, Result,
	ruma::{
		DeviceId, UserId,
		api::client::uiaa::{AuthType, UiaaInfo},
	},
	utils::IterStream,
};
use tuwunel_database::Cbor;
use tuwunel_service::{
	Services,
	users::{NewDevice, PASSWORD_SENTINEL},
};

use super::{assert_keys, authenticated, signing_keys, upload};

type Endpoint = (Method, String, Value);

const STAGE: &str = "m.oauth";

#[derive(Clone, Copy, Debug)]
enum Approved {
	/// On the account page; the client sends the stage itself.
	Page,

	/// By the single sign-on callback, which completes the stage.
	Callback,
}

#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn exercise(services: &Services, base: &str) -> Result {
	for approved in [Approved::Page, Approved::Callback] {
		exercise_case(services, base, approved).await?;
	}

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise_case(services: &Services, base: &str, approved: Approved) -> Result {
	let localpart = format!("approved-{approved:?}").to_lowercase();
	let user = UserId::parse_with_server_name(&localpart, services.globals.server_name())?;
	let token = format!("key-reset-approval-access-token-{localpart}");

	services
		.users
		.create(&user, Some(PASSWORD_SENTINEL), Some("sso"))
		.await?;

	let new_device = NewDevice {
		access_token: Some(&token),
		..Default::default()
	};

	let device = services
		.users
		.create_device(&user, new_device)
		.await?;

	let other = services
		.users
		.create_device(&user, NewDevice::default())
		.await?;

	services
		.users
		.mark_oidc_device(&user, &device, "test");

	let url = format!("{base}/_matrix/client/v3/keys/device_signing/upload");
	let replacement = signing_keys(&user)?;
	let response = upload(services, &url, &token, &signing_keys(&user)?).await?;

	assert_eq!(response.status(), StatusCode::OK);

	// Once approved, an upload is no longer challenged, so each session is opened before.
	let endpoints = endpoints(&other);
	let openings = 0..=endpoints.len();
	let sessions: Vec<_> = openings
		.stream()
		.then(async |_| challenge(services, &url, &token, &replacement).await)
		.try_collect()
		.await?;

	services
		.users
		.allow_cross_signing_replacement(&user)?;

	if matches!(approved, Approved::Callback) {
		for session in &sessions {
			complete_as_callback(services, session).await?;
		}
	}

	let auth = |session: &str| match approved {
		| Approved::Page => json!({"type": STAGE, "session": session}),
		| Approved::Callback => json!({"session": session}),
	};

	let answers: Vec<_> = endpoints
		.iter()
		.zip(&sessions)
		.stream()
		.then(async |((method, path, body), session)| {
			let response = services
				.client
				.clients
				.default
				.request(method.clone(), format!("{base}/_matrix/client/{path}"))
				.bearer_auth(&token)
				.json(&authenticated(body.clone(), auth(session)))
				.send()
				.await?;

			let status = response.status();
			let answer: Value = response.json().await?;

			Ok::<_, ReqwestError>((path, status, answer["errcode"].clone()))
		})
		.try_collect()
		.await?;

	let errcode = match approved {
		| Approved::Page => json!("M_FORBIDDEN"),
		| Approved::Callback => Value::Null,
	};

	let refused: Vec<_> = endpoints
		.iter()
		.map(|(_, path, _)| (path, StatusCode::UNAUTHORIZED, errcode.clone()))
		.collect();

	assert_eq!(answers, refused, "{approved:?}");
	assert!(services.users.is_active_local(&user).await);
	assert!(!services.users.has_password(&user).await?);
	assert!(services.users.device_exists(&user, &other).await);

	let session = sessions
		.last()
		.expect("a session for the key upload");

	let alone = json!({"auth": {"session": session}});
	let response = upload(services, &url, &token, &alone).await?;

	assert_eq!(response.status(), StatusCode::OK);
	assert_keys(services, &user, &replacement).await?;

	services.db["oidccskeybypass_userid"].raw_put(&user, Cbor(SystemTime::UNIX_EPOCH));

	// The approval has run out, so the same session asks for the stage once more.
	let later = authenticated(signing_keys(&user)?, json!({"session": session}));
	let asked = challenge(services, &url, &token, &later).await?;
	let stored = services
		.uiaa
		.get_uiaa_session_by_session_id(session)
		.await;

	assert_eq!(asked, *session);
	assert!(stored.is_some_and(|(.., info)| info.completed.is_empty()));
	assert_keys(services, &user, &replacement).await
}

/// Every endpoint but the key upload that asks for interactive authentication.
///
/// Deactivation comes last, since it ends the session the others are asked with.
fn endpoints(other: &DeviceId) -> Vec<Endpoint> {
	let email = json!({"sid": "sid", "client_secret": "secret"});
	let password = json!({"new_password": "a-first-password"});

	cfg!(feature = "email")
		.then(|| (Method::POST, "v3/account/3pid/add".to_owned(), email))
		.into_iter()
		.chain([
			(Method::POST, "v1/login/get_token".to_owned(), json!({})),
			(Method::POST, "v3/account/password".to_owned(), password),
			(Method::DELETE, format!("v3/devices/{other}"), json!({})),
			(Method::POST, "v3/delete_devices".to_owned(), json!({"devices": [other]})),
			(Method::POST, "v3/account/deactivate".to_owned(), json!({})),
		])
		.collect()
}

#[tracing::instrument(level = "debug", skip_all)]
async fn challenge(services: &Services, url: &str, token: &str, body: &Value) -> Result<String> {
	let response = upload(services, url, token, body).await?;

	assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

	let challenge: Value = response.json().await?;

	assert_eq!(challenge["flows"], json!([{"stages": [STAGE]}]));
	assert_eq!(challenge["completed"], Value::Null, "no stage is left to complete");

	let session = challenge["session"]
		.as_str()
		.expect("UIAA session")
		.to_owned();

	Ok(session)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn complete_as_callback(services: &Services, session: &str) -> Result {
	let Some((user, device, info)) = services
		.uiaa
		.get_uiaa_session_by_session_id(session)
		.await
	else {
		return Err!("the challenge stored no session");
	};

	let info = UiaaInfo { completed: vec![AuthType::OAuth], ..info };

	services
		.uiaa
		.update_uiaa_session(&user, &device, session, Some(&info));

	Ok(())
}
