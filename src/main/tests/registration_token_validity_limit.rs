//! Asking whether a registration token is valid is limited for each address.
//!
//! Every guess from one address draws on the same allowance, and a question the
//! closed route refuses draws on none.

#![cfg(test)]

use reqwest::{Error as ReqwestError, Response, StatusCode, header::RETRY_AFTER};
use serde_json::Value;
use tuwunel_core::{Config, Result};
use tuwunel_service::Services;

use self::{config::amend, fixture::boot, restore::restore};

#[expect(
	dead_code,
	reason = "Only listener readiness is shared with the client API harness."
)]
mod client;

#[path = "fixture/config.rs"]
mod config;
mod fixture;
#[path = "fixture/restore.rs"]
mod restore;

const TOKEN: &str = "validity-limit-token";
const BURST: usize = 5;

const OPTIONS: [&str; 4] = [
	"logging.enable=false",
	"http.ip_source=\"x_real_ip\"",
	"registration.enable=true",
	"registration.token=\"validity-limit-token\"",
];

/// Each address may ask five times at once, whatever token it asks about.
///
/// The refusal names the wait, and no other address feels it. While registration
/// is closed the route refuses for that reason and counts nothing.
#[test]
fn registration_token_validity_limit() -> Result {
	boot("registration-token-validity-limit", OPTIONS, async |services, base| {
		let original = amend(services, |mut config: Config| {
			config.registration.enable = false;
			config
		})?;

		for _ in 0..=BURST {
			let response = ask(services, base, "192.0.2.1", TOKEN).await?;

			assert_eq!(response.status(), StatusCode::FORBIDDEN, "registration closed");
		}

		restore(services, &original)?;

		for guess in 0..BURST {
			let response = ask(services, base, "192.0.2.1", &format!("guess-{guess}")).await?;

			assert_eq!(valid(response).await?, Some(false), "guess {guess}");
		}

		let refused = ask(services, base, "192.0.2.1", TOKEN).await?;

		assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
		assert!(refused.headers().contains_key(RETRY_AFTER));

		let body: Value = refused
			.json()
			.await
			.map_err(ReqwestError::without_url)?;

		assert_eq!(body["errcode"], "M_LIMIT_EXCEEDED", "{body}");

		let elsewhere = ask(services, base, "192.0.2.2", TOKEN).await?;

		assert_eq!(valid(elsewhere).await?, Some(true), "another address");

		Ok(())
	})
}

#[tracing::instrument(level = "debug", skip_all)]
async fn ask(services: &Services, base: &str, address: &str, token: &str) -> Result<Response> {
	services
		.client
		.clients
		.default
		.get(format!("{base}/_matrix/client/v1/register/m.login.registration_token/validity"))
		.query(&[("token", token)])
		.header("x-real-ip", address)
		.send()
		.await
		.map_err(|error| error.without_url().into())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn valid(response: Response) -> Result<Option<bool>> {
	assert_eq!(response.status(), StatusCode::OK);

	let body: Value = response
		.json()
		.await
		.map_err(ReqwestError::without_url)?;

	let valid = body["valid"].as_bool();

	Ok(valid)
}
