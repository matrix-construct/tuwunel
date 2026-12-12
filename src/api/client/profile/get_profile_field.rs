use axum::extract::State;
use ruma::{
	api::client::profile::get_profile_field::v3::{Request, Response},
	profile::{ProfileFieldName, ProfileFieldValue},
};
use tuwunel_core::{Err, Result};

use super::{invalid_value, shared_rooms_check};
use crate::RumaInline;

/// # `GET /_matrix/client/v3/profile/{userId}/{field}`
///
/// Gets the profile key-value field of a user, as per MSC4133.
///
/// - If user is on another server and we do not have a local copy already fetch
///   `timezone` over federation
/// - An unset `displayname` or `avatar_url` is a 200 with the field omitted, as
///   before Matrix 1.16; other unset fields are a 404 per MSC4133.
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

	let value = services
		.profile
		.profile_key(&body.user_id, &body.field)
		.await
		.map(Some)
		.or_else(|error| {
			(legacy && error.is_not_found())
				.then_some(None)
				.ok_or(error)
		})?
		.map(|value| ProfileFieldValue::new(body.field.as_str(), value))
		.transpose()
		.map_err(|_| invalid_value(&body.user_id, &body.field))?;

	Ok(Response { value })
}
