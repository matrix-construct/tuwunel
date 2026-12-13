#![cfg(test)]
#![cfg(feature = "synapse_admin")]

use reqwest::Method;
use serde_json::{Value, from_str, json};
use tuwunel_core::Result;
use tuwunel_service::Services;

use self::{
	client::{Client, register},
	fixture::boot,
};

#[expect(dead_code)] // Room creation and field reads go unused here.
mod client;
mod fixture;

#[path = "client/admin_api.rs"]
mod admin_api;

#[path = "client/get.rs"]
mod get;

const ADMIN_TOKEN: &str = "pusher-devices-admin-access-token-0001";
const ALICE_TOKEN: &str = "pusher-devices-alice-access-token-0001";
const BOB_TOKEN: &str = "pusher-devices-bob-access-token-00001";
const LEGACY_TOKEN: &str = "pusher-devices-legacy-access-token-001";

const PUSHKEY: &str = "pusher-devices-pushkey";

const LEGACY_ROW: (&str, &[u8]) = (
	"pusher-devices-legacy",
	br#"{"pushkey":"pusher-devices-legacy","app_id":"org.example.app","kind":"http","data":{"url":"https://push.example.org/_matrix/push/v1/notify"},"app_display_name":"Tuwunel Test","device_display_name":"Phone","lang":"en"}"#,
);

const LEGACY_APPEND_ROW: (&str, &[u8]) = (
	"pusher-devices-legacy-append",
	br#"{"pushkey":"pusher-devices-legacy-append","app_id":"org.example.app","kind":"http","data":{"url":"https://push.example.org/_matrix/push/v1/notify"},"app_display_name":"Tuwunel Test","device_display_name":"Phone","lang":"en","append":true}"#,
);

/// Two users registering one pushkey through the HTTP router each keep their
/// own pusher's device.
///
/// The pushkey stands for one browser subscription, so both registrations send
/// `append`. The client listing omits the device, and the admin listing names
/// the device that registered each user's pusher. For a pusher stored before
/// pushers carried their device, the admin listing names the device of its
/// pushkey's legacy mapping.
#[test]
fn sharers_keep_their_own_devices() -> Result {
	let options = ["admin.room.create=true", "registration.grant_admin_to_first_user=false"];

	boot("pusher-devices", options, check_listings)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn check_listings(services: &Services, base: &str) -> Result {
	let admin_id = register(services, "pusheradmin", ADMIN_TOKEN).await?;

	services.admin.make_user_admin(&admin_id).await?;

	let client = |token| Client { services, base, token };
	let admin = client(ADMIN_TOKEN);

	for (localpart, token) in [("pusheralice", ALICE_TOKEN), ("pusherbob", BOB_TOKEN)] {
		register(services, localpart, token).await?;
		client(token)
			.post("pushers/set", &pusher())
			.await?;
	}

	for token in [ALICE_TOKEN, BOB_TOKEN] {
		let (user_id, device_id, _) = services
			.users
			.find_from_access_token(token)
			.await?;

		let listed = client(token).get("pushers").await?;
		let listed = &listed["pushers"][0];

		assert_eq!(listed["pushkey"], PUSHKEY, "{user_id} lists its pusher");
		assert!(listed.get("device_id").is_none(), "{user_id}'s listing carries no device");

		let path = format!("v1/users/{user_id}/pushers");
		let admin_listed = admin
			.admin_api(Method::GET, &path, &json!({}), 200)
			.await?;

		let admin_listed: Value = from_str(&admin_listed)?;

		assert_eq!(
			admin_listed["pushers"][0]["device_id"],
			device_id.as_str(),
			"the admin listing shows {user_id}'s own device"
		);
	}

	check_legacy_listing(services, &admin).await
}

/// Checks that the admin listing names the mapped device of both legacy pusher
/// shapes.
///
/// The user's pushers are stored as earlier releases wrote them, with and
/// without `append`, each beside its pushkey's legacy mapping.
async fn check_legacy_listing(services: &Services, admin: &Client<'_>) -> Result {
	let user_id = register(services, "pusherlegacy", LEGACY_TOKEN).await?;
	let (_, device_id, _) = services
		.users
		.find_from_access_token(LEGACY_TOKEN)
		.await?;

	let pushers = services.db.get("senderkey_pusher")?;
	let mappings = services.db.get("pushkey_deviceid")?;

	for (pushkey, row) in [LEGACY_ROW, LEGACY_APPEND_ROW] {
		pushers.put_raw((&user_id, pushkey), row);
		mappings.insert(pushkey, device_id.as_bytes());
	}

	let path = format!("v1/users/{user_id}/pushers");
	let listed = admin
		.admin_api(Method::GET, &path, &json!({}), 200)
		.await?;

	let listed: Value = from_str(&listed)?;
	let listed = listed["pushers"]
		.as_array()
		.cloned()
		.unwrap_or_default();

	assert_eq!(listed.len(), 2, "both legacy pushers are listed");

	for pusher in listed {
		assert_eq!(
			pusher["device_id"],
			device_id.as_str(),
			"{} names its mapped device",
			pusher["pushkey"]
		);
	}

	Ok(())
}

fn pusher() -> Value {
	json!({
		"kind": "http",
		"app_id": "org.example.app",
		"pushkey": PUSHKEY,
		"app_display_name": "Tuwunel Test",
		"device_display_name": "Phone",
		"lang": "en",
		"data": { "url": "https://push.example.org/_matrix/push/v1/notify" },
		"append": true,
	})
}
