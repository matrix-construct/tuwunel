mod delete_devices;
mod devices;
mod devices_device;

use std::borrow::Cow;

use ruma::{UserId, api::IncomingRequest};
use tuwunel_core::{Result, debug};
use tuwunel_service::Services;

pub(crate) use self::{
	delete_devices::delete_devices_route,
	devices::get_devices_route,
	devices_device::{delete_device_route, get_device_route, update_device_route},
};
use crate::{Ruma, router::auth_uiaa, utils::manages_own_devices};

/// Authorizes the removal of devices, and returns the user they belong to.
///
/// An appservice that manages its own devices (MSC4190) is asked for nothing
/// more; every other sender completes user-interactive authentication.
#[tracing::instrument(level = "debug", skip_all)]
async fn authorize_removal<'a, T>(
	services: &Services,
	body: &'a Ruma<T>,
) -> Result<Cow<'a, UserId>>
where
	T: IncomingRequest + Send + Sync + 'static,
{
	if manages_own_devices(body.appservice_info.as_ref()) {
		let sender_user = body.sender_user();

		debug!(%sender_user, "Skipping UIAA for an appservice that manages devices (MSC4190)");

		return Ok(Cow::Borrowed(sender_user));
	}

	auth_uiaa(services, body).await.map(Cow::Owned)
}
