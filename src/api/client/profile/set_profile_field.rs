use axum::extract::State;
use ruma::api::client::profile::set_profile_field::v3::{Request, Response};
use tuwunel_core::Result;

use super::{field_check, owner_check, resolve_propagation};
use crate::{ClientIp, Ruma, utils::ping_presence};

/// # `PUT /_matrix/client/v3/profile/{user_id}/{field}`
///
/// Updates the profile key-value field of a user.
///
/// Stabilized as part of Matrix 1.16 (MSC4133); ruma's history block keeps the
/// unstable `uk.tcpip.msc4133` path mounted for older clients.
///
/// This also handles the avatar_url and displayname being updated.
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		%client,
	),
)]
pub(crate) async fn set_profile_field_route(
	State(services): State<crate::State>,
	ClientIp(client): ClientIp,
	body: Ruma<Request>,
) -> Result<Response> {
	let field = body.value.field_name();

	field_check(&services, &body, &field).await?;
	owner_check(&body, &body.user_id)?;

	let propagation = resolve_propagation(&body.propagate_to);

	services
		.profile
		.set_profile_keys(
			&body.user_id,
			&[(field, Some(body.value.value().into_owned()))],
			Some(propagation),
		)
		.await?;

	ping_presence(&services, &body, &body.user_id, client).await?;

	Ok(Response {})
}
