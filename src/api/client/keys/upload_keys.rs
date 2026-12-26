use axum::extract::State;
use ruma::{
	DeviceId, UserId, api::client::keys::upload_keys, encryption::DeviceKeys, serde::Raw,
};
use tuwunel_core::{Err, Result, err};
use tuwunel_service::Services;

use crate::RumaInline;

/// # `POST /_matrix/client/r0/keys/upload`
///
/// Publish end-to-end encryption keys for the sender device.
///
/// - Adds one time keys
/// - Stores the device keys; the same keys sent again keep the signatures they
///   have
pub(crate) async fn upload_keys_route(
	State(services): State<crate::State>,
	body: RumaInline<upload_keys::v3::Request>,
) -> Result<upload_keys::v3::Response> {
	let sender_user = body.sender_user();
	let sender_device = body.sender_device()?;

	services
		.users
		.add_one_time_keys(
			sender_user,
			sender_device,
			&body.one_time_keys,
			services.config.encryption.one_time_key_limit,
		)
		.await?;

	let fallback_keys = body
		.fallback_keys
		.iter()
		.map(|(id, val)| (id.as_ref(), val));

	services
		.users
		.add_fallback_keys(sender_user, sender_device, fallback_keys)
		.await?;

	if let Some(device_keys) = body.device_keys.as_ref() {
		store_device_keys(&services, sender_user, sender_device, device_keys).await?;
	}

	Ok(upload_keys::v3::Response {
		one_time_key_counts: services
			.users
			.count_one_time_keys(sender_user, sender_device)
			.await,
	})
}

async fn store_device_keys(
	services: &Services,
	sender_user: &UserId,
	sender_device: &DeviceId,
	device_keys: &Raw<DeviceKeys>,
) -> Result {
	let new_keys = device_keys.deserialize().map_err(|e| {
		err!(Request(BadJson(debug_warn!(
			?device_keys,
			"Invalid device keys JSON uploaded by client: {e}"
		))))
	})?;

	if new_keys.user_id != sender_user {
		return Err!(Request(Unknown(
			"User ID in keys uploaded does not match your own user ID"
		)));
	}
	if new_keys.device_id != sender_device {
		return Err!(Request(Unknown(
			"Device ID in keys uploaded does not match your own device ID"
		)));
	}

	services
		.users
		.add_device_keys(sender_user, sender_device, device_keys)
		.await
}
