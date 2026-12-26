#![cfg(test)]

#[expect(
	dead_code,
	reason = "Only registration and listener readiness are shared with the client API harness."
)]
mod client;

mod fixture;

#[path = "fixture/config.rs"]
mod config;

use reqwest::{Error as ReqwestError, StatusCode};
use serde_json::{Value, json};
use tuwunel_core::Result;
use tuwunel_service::Services;

use self::{
	client::{Client, field, register},
	config::amend,
	fixture::boot,
};

const TOKEN: &str = "openid-userinfo-access-token-of-its-user";

/// An OpenID token names its user until it expires.
///
/// An expired token and one never issued are both refused with
/// `M_UNKNOWN_TOKEN`.
#[test]
fn openid_userinfo() -> Result { boot("openid-userinfo", [], exercise) }

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	let user = register(services, "openid", TOKEN).await?;
	let client = Client { services, base, token: TOKEN };
	let request = format!("user/{user}/openid/request_token");
	let good = client.post(&request, &json!({})).await?;
	let answer = userinfo(services, base, field(&good, "access_token")?).await?;

	assert_eq!(answer, (StatusCode::OK, json!({ "sub": user })));

	amend(services, |mut config| {
		config.authentication.openid_token_ttl = 0;
		config
	})?;

	let expired = client.post(&request, &json!({})).await?;

	for token in [field(&expired, "access_token")?, "never-issued"] {
		let (status, body) = userinfo(services, base, token).await?;

		assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
		assert_eq!(body["errcode"], "M_UNKNOWN_TOKEN", "{body}");
	}

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn userinfo(services: &Services, base: &str, token: &str) -> Result<(StatusCode, Value)> {
	let response = services
		.client
		.clients
		.default
		.get(format!("{base}/_matrix/federation/v1/openid/userinfo"))
		.query(&[("access_token", token)])
		.send()
		.await
		.map_err(ReqwestError::without_url)?;

	let status = response.status();

	let body = response
		.json()
		.await
		.map_err(ReqwestError::without_url)?;

	Ok((status, body))
}
