#![cfg(test)]

#[expect(
	dead_code,
	reason = "Only the requests are shared with the client API harness."
)]
mod client;

mod fixture;

use serde_json::json;
use tuwunel_core::{Result, ruma::UserId};
use tuwunel_service::Services;

use self::{
	client::{Client, field},
	fixture::boot,
};

/// A guest can choose only its device's display name.
///
/// A login type, a username, a password, a device ID and `refresh_token` are all
/// ignored, so the session neither expires nor refreshes.
#[test]
fn guest_registration() -> Result {
	let options = [
		"registration.enable=true",
		"registration.guests.enable=true",
		"registration.token=\"guest-registration-token\"",
	];

	boot("guest-registration", options, exercise)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	let guest = Client { services, base, token: "" };
	let body = json!({
		"type": "m.login.application_service",
		"username": "chosen",
		"password": "guest-registration-password",
		"device_id": "CHOSEN",
		"initial_device_display_name": "Visitor",
		"refresh_token": true,
	});

	let registered = guest.post("register?kind=guest", &body).await?;
	let user_id = <&UserId>::try_from(field(&registered, "user_id")?)?;
	let device_id = field(&registered, "device_id")?;
	let device = services
		.users
		.get_device_metadata(user_id, device_id.into())
		.await?;

	assert!(services.users.is_guest(user_id).await, "{registered}");
	assert_ne!(user_id.localpart(), "chosen");
	assert_ne!(device_id, "CHOSEN");
	assert_eq!(device.display_name.as_deref(), Some("Visitor"));
	assert_eq!(registered.get("refresh_token"), None, "{registered}");
	assert_eq!(registered.get("expires_in_ms"), None, "{registered}");

	Ok(())
}
