use axum::extract::State;
use ruma::api::client::profile::delete_profile_field::v3::{Request, Response};
use tuwunel_core::{Err, Result};
use tuwunel_service::presence::Ping;

use super::{field_check, resolve_propagation};
use crate::{ClientIp, Ruma};

/// # `DELETE /_matrix/client/v3/profile/{user_id}/{field}`
///
/// Deletes the profile key-value field of a user, as per MSC4133.
///
/// This also handles the avatar_url and displayname being updated.
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		%client,
	),
)]
pub(crate) async fn delete_profile_field_route(
	State(services): State<crate::State>,
	ClientIp(client): ClientIp,
	body: Ruma<Request>,
) -> Result<Response> {
	let sender_user = body.sender_user();

	field_check(&services, &body, &body.field).await?;

	if *sender_user != body.user_id
		&& !body
			.appservice_info
			.as_ref()
			.is_some_and(|registration| registration.is_user_match(&body.user_id))
	{
		return Err!(Request(Forbidden("You cannot update the profile of another user")));
	}

	let propagation = resolve_propagation(&body.propagate_to);

	services
		.profile
		.set_profile_keys(&body.user_id, &[(body.field.clone(), None)], Some(propagation))
		.await?;

	// Presence update
	let ping = Ping {
		device_id: body.sender_device.as_deref(),
		client_ip: Some(client),
		appservice: body.appservice_info.as_ref(),
		..Default::default()
	};

	services
		.presence
		.maybe_ping_presence(&body.user_id, ping)
		.await?;

	Ok(Response {})
}
