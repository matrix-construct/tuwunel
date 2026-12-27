#![cfg(test)]

use std::iter::once;

use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use tuwunel_core::{
	Result,
	ruma::{ServerName, server_name},
	utils::time::now_secs,
};
use tuwunel_service::Services;

use self::{
	client::{Client, register},
	fixture::boot,
};

#[expect(dead_code)] // Only the admin API and one directory search are requested.
mod client;
mod fixture;

#[path = "client/admin_api.rs"]
mod admin_api;

const ADMIN_TOKEN: &str = "federation-destinations-admin-access-token";
const HOUR: u64 = 60 * 60;

/// A name whose last failure is long past is no destination.
///
/// The list leaves it out and the details and rooms routes answer as for a name
/// never seen, while a reset still removes its rows. A client's search of
/// another server's directory records no failure, so it adds no destination.
#[test]
fn an_expired_failure_names_no_destination() -> Result {
	let options = ["admin.room.create=true", "registration.grant_admin_to_first_user=false"]
		.into_iter()
		.chain(once("network.http.ip_range_denylist=[]"));

	boot("federation-destinations", options, exercise)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	let admin_id = register(services, "destinationsadmin", ADMIN_TOKEN).await?;

	services.admin.make_user_admin(&admin_id).await?;

	let admin = Client { services, base, token: ADMIN_TOKEN };
	let search = admin
		.post_url(&admin.url("publicRooms?server=127.0.0.1:1"), &json!({}))
		.await?;

	assert_eq!(search.status(), StatusCode::BAD_GATEWAY);

	let expired = server_name!("expired.example");
	let recent = server_name!("recent.example");

	put_failure(services, expired, 16 * 24 * HOUR);
	put_failure(services, recent, HOUR);

	let list: Value = serde_json::from_str(&get(&admin, "destinations", 200).await?)?;

	assert_eq!(list["total"], 1, "{list}");
	assert_eq!(list["destinations"][0]["destination"], recent.as_str(), "{list}");

	for (server, expected) in [(expired, 404), (recent, 200)] {
		get(&admin, &format!("destinations/{server}"), expected).await?;
		get(&admin, &format!("destinations/{server}/rooms"), expected).await?;
	}

	let reset = format!("v1/federation/destinations/{expired}/reset_connection");

	for expected in [200, 404] {
		admin
			.admin_api(Method::POST, &reset, &json!({}), expected)
			.await?;
	}

	Ok(())
}

/// Write the row a failure `age_secs` ago left.
///
/// Its first byte classes the failure, zero for a transient one.
fn put_failure(services: &Services, server: &ServerName, age_secs: u64) {
	let secs = now_secs().saturating_sub(age_secs);
	let bucket = secs
		.checked_div(services.config.sending.timeout)
		.expect("a timeout of zero is not configured");

	let row: Vec<u8> = once(0).chain(secs.to_be_bytes()).collect();

	services.db["servername_status"].put_raw((server, bucket), row);
}

#[tracing::instrument(level = "debug", skip_all)]
async fn get(admin: &Client<'_>, path: &str, expected: u16) -> Result<String> {
	let path = format!("v1/federation/{path}");

	admin
		.admin_api(Method::GET, &path, &json!({}), expected)
		.await
}
