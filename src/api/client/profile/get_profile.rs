use axum::extract::State;
use futures::StreamExt;
use ruma::api::client::profile::get_profile::v3::{Request, Response};
use tuwunel_core::{Err, Result};

use super::shared_rooms_check;
use crate::RumaInline;

/// # `GET /_matrix/client/v3/profile/{userId}`
///
/// Returns the displayname, avatar_url, blurhash, and tz of the user.
///
/// - If user is on another server and we do not have a local copy already,
///   fetch profile over federation.
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		user_id = %body.user_id,
	),
)]
pub(crate) async fn get_profile_route(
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

	let response = services
		.profile
		.all_profile_keys(&body.user_id)
		.collect()
		.await;

	Ok(response)
}
