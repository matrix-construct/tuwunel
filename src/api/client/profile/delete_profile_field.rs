use axum::extract::State;
use ruma::api::client::profile::delete_profile_field::v3::{Request, Response};
use tuwunel_core::Result;

use super::{field_check, owner_check, resolve_propagation};
use crate::{ClientIp, Ruma, utils::ping_presence};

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
	field_check(&services, &body, &body.field).await?;
	owner_check(&body, &body.user_id)?;

	let propagation = resolve_propagation(&body.propagate_to);

	services
		.profile
		.set_profile_keys(&body.user_id, &[(body.field.clone(), None)], Some(propagation))
		.await?;

	ping_presence(&services, &body, &body.user_id, client).await?;

	Ok(Response {})
}
