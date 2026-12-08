use axum::extract::State;
use synapse_admin_api::mas::upsert_device::{Request, Response};
use tuwunel_core::Result;
use tuwunel_service::users::NewDevice;

use super::{Mas, existing_user};
use crate::Ruma;

/// # `POST /_synapse/mas/upsert_device`
pub(crate) async fn upsert_device_route(
	_mas: Mas,
	State(services): State<crate::State>,
	body: Ruma<Request>,
) -> Result<Response> {
	let user_id = existing_user(services, &body.localpart).await?;

	let created = if services
		.users
		.device_exists(&user_id, &body.device_id)
		.await
	{
		if let Some(display_name) = body.display_name.as_deref() {
			services
				.users
				.rename_device(&user_id, &body.device_id, display_name)
				.await?;
		}

		false
	} else {
		let new_device = NewDevice {
			device_id: Some(body.device_id.as_ref()),
			initial_device_display_name: body.display_name.as_deref(),
			..Default::default()
		};

		services
			.users
			.create_device(&user_id, new_device)
			.await?;

		true
	};

	Ok(Response::new(created))
}
