use axum::extract::State;
use futures::{StreamExt, TryStreamExt};
use ruma::OwnedDeviceId;
use synapse_admin_api::mas::sync_devices::{Request, Response};
use tuwunel_core::{
	Result,
	utils::stream::{BroadbandExt, IterStream, ReadyExt, TryBroadbandExt},
};
use tuwunel_service::users::NewDevice;

use super::{Mas, existing_user};
use crate::Ruma;

/// # `POST /_synapse/mas/sync_devices`
pub(crate) async fn sync_devices_route(
	_mas: Mas,
	State(services): State<crate::State>,
	body: Ruma<Request>,
) -> Result<Response> {
	let user_id = existing_user(services, &body.localpart).await?;

	let current: Vec<OwnedDeviceId> = services
		.users
		.all_device_ids(&user_id)
		.map(ToOwned::to_owned)
		.collect()
		.await;

	let added = || {
		body.devices
			.iter()
			.filter(|device_id| !current.contains(*device_id))
	};

	// Checked before any removal, so a refused addition leaves every device.
	added()
		.try_stream()
		.broad_and_then(async |device_id| {
			services
				.users
				.check_device_id(&user_id, Some(device_id.as_ref()))
				.await
		})
		.try_collect::<()>()
		.await?;

	// Every removal runs to its end; the first error then fails the sync.
	current
		.iter()
		.filter(|device_id| !body.devices.contains(*device_id))
		.stream()
		.broad_then(async |device_id| {
			services
				.users
				.remove_unissued_device(&user_id, device_id)
				.await
		})
		.ready_fold(Ok(()), Result::and)
		.await?;

	added()
		.try_stream()
		.broad_and_then(async |device_id| {
			let new_device = NewDevice {
				device_id: Some(device_id.as_ref()),
				..Default::default()
			};

			services
				.users
				.create_device(&user_id, new_device)
				.await
				.map(|_| ())
		})
		.try_collect::<()>()
		.await?;

	Ok(Response::new())
}
