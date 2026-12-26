use std::time::Duration;

use reqwest::{Response, StatusCode};
use serde_json::Value;
use tokio::time::sleep;
use tuwunel_core::{Result, implement};
use tuwunel_service::oauth::server::{DEVICE_CODE_GRANT, DeviceGrant};

use super::{API, Site};

// Longer than the four seconds a device has to leave between two polls.
const PATIENCE: Duration = Duration::from_millis(4100);

/// A device that polls a pending sign-in too often is told to slow down.
///
/// That answer writes nothing. Once approved, the device gets its tokens however
/// soon it asks.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn polling(site: &Site<'_>) -> Result {
	let client_id = site.register_app().await?;
	let oidc = site.services.oauth.get_server()?;
	let grant = oidc.create_device_grant(&client_id, API);

	assert_eq!(error(site.poll(&grant).await?).await?, "authorization_pending");

	let polled = stored(site, &grant).await?;

	assert_eq!(error(site.poll(&grant).await?).await?, "slow_down");
	assert_eq!(stored(site, &grant).await?, polled, "a refused poll wrote its grant");

	sleep(PATIENCE).await;

	assert_eq!(error(site.poll(&grant).await?).await?, "authorization_pending");

	let response = site.approved(&grant).await?;

	assert_eq!(response.status(), StatusCode::OK, "an approved grant polled at once");

	Ok(())
}

#[implement(Site, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn poll(&self, grant: &DeviceGrant) -> Result<Response> {
	let form = [
		("grant_type", DEVICE_CODE_GRANT),
		("device_code", grant.device_code.as_str()),
		("client_id", &grant.client_id),
	];

	self.post("token", &form).await
}

#[implement(Site, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn approved(&self, grant: &DeviceGrant) -> Result<Response> {
	let oidc = self.services.oauth.get_server()?;

	oidc.verify_device_grant(&grant.user_code, &self.user, None)
		.await?;

	oidc.approve_device_grant(&grant.user_code, self.user.clone(), None)
		.await?;

	self.poll(grant).await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn error(response: Response) -> Result<String> {
	assert_eq!(response.status(), StatusCode::BAD_REQUEST);

	let body: Value = response.json().await?;

	let error = body["error"]
		.as_str()
		.unwrap_or_default()
		.to_owned();

	Ok(error)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn stored(site: &Site<'_>, grant: &DeviceGrant) -> Result<Vec<u8>> {
	site.services.db["oidcdevicecode_devicegrant"]
		.get(&grant.device_code)
		.await
		.map(|row| row.to_vec())
}
