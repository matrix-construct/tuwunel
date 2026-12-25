use axum::extract::State;
use ruma::{
	api::client::profile::get_profile_field::v3::{Request, Response},
	profile::{ProfileFieldName, ProfileFieldValue},
};
use serde_json::Value;
use tuwunel_core::{Err, Result, utils::result::NotFound};

use super::{invalid_value, shared_rooms_check};
use crate::{RumaInline, utils::is_owner};

/// # `GET /_matrix/client/v3/profile/{userId}/{field}`
///
/// Gets the profile key-value field of a user, as per MSC4133.
///
/// - If user is on another server and we do not have a local copy already fetch
///   `timezone` over federation
/// - An unset field is a 404, but the profile's owner gets a 200 without the
///   field for `displayname` and `avatar_url`. Element Classic iOS reads its own
///   two before its first sync, bridges on older mautrix-go read a ghost's avatar
///   before setting it, and both stop at an error.
/// - A stored `null` reads as unset in the fields that cannot hold one.
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		user_id = %body.user_id,
		field = %body.field,
	),
)]
pub(crate) async fn get_profile_field_route(
	State(services): State<crate::State>,
	body: RumaInline<Request>,
) -> Result<Response> {
	shared_rooms_check(&services, &body, &body.user_id).await?;

	if !services.globals.user_is_local(&body.user_id) {
		services
			.profile
			.fetch_remote_profile(&body.user_id)
			.await?;
	}

	if !services.users.exists(&body.user_id).await {
		// Return 404 if this user doesn't exist and we couldn't fetch it over
		// federation
		return Err!(Request(NotFound("Profile was not found.")));
	}

	let legacy =
		matches!(body.field, ProfileFieldName::AvatarUrl | ProfileFieldName::DisplayName);

	let nullable = !legacy && body.field != ProfileFieldName::TimeZone;
	let value = services
		.profile
		.profile_key(&body.user_id, &body.field)
		.await
		.optional()?
		.filter(|value: &Value| nullable || !value.is_null())
		.map(|value| ProfileFieldValue::new(body.field.as_str(), value))
		.transpose()
		.map_err(|_| invalid_value(&body.user_id, &body.field))?;

	let owner =
		|| is_owner(body.sender_user.as_deref(), &body.user_id, body.appservice_info.as_ref());

	if value.is_none() && !(legacy && owner()) {
		return Err!(Request(NotFound("The requested profile key does not exist.")));
	}

	Ok(Response { value })
}
