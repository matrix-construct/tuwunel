#![cfg(test)]
#![cfg(feature = "synapse_admin")]

use reqwest::Method;
use serde_json::{Value, json};
use tuwunel_core::Result;
use tuwunel_service::Services;

use self::{
	client::{Client, register},
	fixture::boot,
};

#[path = "client/admin_api.rs"]
mod admin_api;
#[expect(dead_code)] // Only the admin API is requested through the client harness.
mod client;
mod fixture;

const ADMIN_TOKEN: &str = "admin-api-target-user-access-token";

const USER_ERRORS: [&str; 2] = ["Can only look up local users", "User not found"];

const DEVICE_ERRORS: [&str; 2] = ["Can only lookup local users", "Unknown user"];

/// Admin endpoints about one user refuse a remote user and an unknown one.
///
/// The device endpoints answer in other words than the rest, as Synapse does.
#[test]
fn a_target_user_is_local_and_known() -> Result {
	let options = ["admin.room.create=true", "registration.grant_admin_to_first_user=false"];

	boot("admin-api-target-user", options, exercise)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	let admin = register(services, "admin", ADMIN_TOKEN).await?;
	let client = Client { services, base, token: ADMIN_TOKEN };

	services.admin.make_user_admin(&admin).await?;

	for (method, version, rest, [remote, unknown]) in [
		(Method::GET, "v2", "", USER_ERRORS),
		(Method::GET, "v1", "/accountdata", USER_ERRORS),
		(Method::GET, "v1", "/media", USER_ERRORS),
		(Method::DELETE, "v1", "/media", USER_ERRORS),
		(Method::GET, "v2", "/devices", DEVICE_ERRORS),
	] {
		for (user_id, status, errcode, error) in [
			("@admin:remote.example", 400, "M_INVALID_PARAM", remote),
			("@nobody:localhost", 404, "M_NOT_FOUND", unknown),
		] {
			let path = format!("{version}/users/{user_id}{rest}");
			let answer = client
				.admin_api(method.clone(), &path, &json!({}), status)
				.await?;

			let answer: Value = serde_json::from_str(&answer)?;

			let error = format!("{errcode}: {error}");

			assert_eq!(answer, json!({ "errcode": errcode, "error": error }), "{path}");
		}

		let path = format!("{version}/users/{admin}{rest}");

		client
			.admin_api(method, &path, &json!({}), 200)
			.await?;
	}

	Ok(())
}
