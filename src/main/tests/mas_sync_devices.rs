#![cfg(test)]
#![cfg(feature = "mas")]

use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use tuwunel_core::{
	Result,
	ruma::{DeviceId, UserId, device_id},
};
use tuwunel_service::Services;

use self::{
	client::{Client, accepted, register},
	fixture::boot,
};

#[expect(
	dead_code,
	reason = "Only registration and request helpers are shared with the client API harness."
)]
mod client;

mod fixture;

const TOKEN: &str = "mas-sync-devices-test-access-token";

const MAS_SECRET: &str = "mas-sync-devices-test-mas-secret";

const MAS_DEVICE: &str = "MASDEVICE";

const DEHYDRATED: &str = "DEHYDRATED";

const LISTED: &str = "LISTED";

const MSC3814: &str = "unstable/org.matrix.msc3814.v1/";

/// MAS removes only the devices it could have created.
///
/// A device sync that omits every device keeps the device holding a token this
/// server issued and the dehydrated device, and removes a token-less device. A
/// sync whose addition is refused removes nothing, and one listing a new device
/// creates it. A device delete keeps the issued device and removes a token-less
/// one. With the dehydrated device's record unreadable, both fail with a server
/// error and remove nothing.
#[test]
fn prunes_only_devices_without_a_local_session() -> Result {
	let secret = format!("authentication.mas_secret=\"{MAS_SECRET}\"");

	boot("mas-sync-devices", [secret.as_str()], exercise)
}

async fn exercise(services: &Services, base: &str) -> Result {
	let user_id = register(services, "owner", TOKEN).await?;
	let (_, issued, _) = services.users.find_from_token(TOKEN).await?;
	let client = Client { services, base, token: TOKEN };
	let mas = Client { token: MAS_SECRET, ..client };
	let localpart = user_id.localpart();
	let exists = async |device_id: &DeviceId| {
		services
			.users
			.device_exists(&user_id, device_id)
			.await
	};

	let session = async || {
		services
			.users
			.find_from_token(TOKEN)
			.await
			.map(|(_, device_id, _)| device_id)
	};

	let upsert = json!({"localpart": localpart, "device_id": MAS_DEVICE});

	assert_eq!(post(&mas, "upsert_device", &upsert).await?, StatusCode::CREATED);
	dehydrate(&client, &user_id).await?;

	let too_long = "d".repeat(513);

	assert_eq!(sync(&mas, localpart, &[too_long.as_str()]).await?, StatusCode::BAD_REQUEST);
	assert!(exists(device_id!(MAS_DEVICE)).await, "a refused sync removed a device");

	assert_eq!(sync(&mas, localpart, &[]).await?, StatusCode::OK);
	assert!(!exists(device_id!(MAS_DEVICE)).await, "an unlisted MAS device stayed");
	assert!(exists(&issued).await, "the sync removed the issued device");
	assert_eq!(session().await?, issued);
	assert!(exists(device_id!(DEHYDRATED)).await, "the sync removed the dehydrated device");

	let dehydrated = services
		.users
		.get_dehydrated_device_id(&user_id)
		.await?;

	assert_eq!(dehydrated, DEHYDRATED);

	assert_eq!(sync(&mas, localpart, &[LISTED]).await?, StatusCode::OK);
	assert!(exists(device_id!(LISTED)).await, "a listed device was not created");

	assert_eq!(delete(&mas, localpart, &issued).await?, StatusCode::NO_CONTENT);
	assert!(exists(&issued).await, "the delete removed the issued device");
	assert_eq!(session().await?, issued);

	assert_eq!(delete(&mas, localpart, device_id!(LISTED)).await?, StatusCode::NO_CONTENT);
	assert!(!exists(device_id!(LISTED)).await, "the delete kept a token-less device");

	let error = StatusCode::INTERNAL_SERVER_ERROR;

	assert_eq!(post(&mas, "upsert_device", &upsert).await?, StatusCode::CREATED);
	services.db["userid_dehydrateddevice"].insert(user_id.as_str(), b"{");

	assert_eq!(sync(&mas, localpart, &[]).await?, error);
	assert_eq!(delete(&mas, localpart, device_id!(MAS_DEVICE)).await?, error);
	assert!(exists(device_id!(MAS_DEVICE)).await, "an unreadable check removed a device");
	assert!(exists(device_id!(DEHYDRATED)).await, "an unreadable check removed a device");

	provisioning_gives_push_rules(&mas).await
}

// The older account is made without rules, as provisioning itself used to.
#[tracing::instrument(level = "debug", skip_all)]
async fn provisioning_gives_push_rules(mas: &Client<'_>) -> Result {
	let services = mas.services;
	let server_name = services.globals.server_name();
	let older = UserId::parse_with_server_name("older", server_name)?;

	services.users.create(&older, None, None).await?;

	for (localpart, status) in [("newer", StatusCode::CREATED), ("older", StatusCode::OK)] {
		let user_id = UserId::parse_with_server_name(localpart, server_name)?;
		let body = json!({ "localpart": localpart, "sub": localpart });

		assert_eq!(post(mas, "provision_user", &body).await?, status, "{localpart}");

		services
			.account_data
			.get_raw(None, &user_id, "m.push_rules")
			.await?;
	}

	Ok(())
}

async fn dehydrate(client: &Client<'_>, user_id: &UserId) -> Result {
	let device = json!({
		"device_id": DEHYDRATED,
		"device_data": {
			"algorithm": "org.matrix.msc3814.v2",
			"device_pickle": "pickle",
			"nonce": "nonce",
		},
		"device_keys": {
			"user_id": user_id,
			"device_id": DEHYDRATED,
			"algorithms": [],
			"keys": {},
			"signatures": {},
		},
	});

	let url = client.client_url(MSC3814, "dehydrated_device");
	let response = client.request(Method::PUT, &url, &device).await?;

	accepted(response).await?;

	Ok(())
}

async fn sync(mas: &Client<'_>, localpart: &str, devices: &[&str]) -> Result<StatusCode> {
	let body = json!({"localpart": localpart, "devices": devices});

	post(mas, "sync_devices", &body).await
}

async fn delete(mas: &Client<'_>, localpart: &str, device_id: &DeviceId) -> Result<StatusCode> {
	let body = json!({"localpart": localpart, "device_id": device_id});

	post(mas, "delete_device", &body).await
}

async fn post(mas: &Client<'_>, endpoint: &str, body: &Value) -> Result<StatusCode> {
	let url = format!("{}/_synapse/mas/{endpoint}", mas.base);
	let response = mas.post_url(&url, body).await?;

	Ok(response.status())
}
