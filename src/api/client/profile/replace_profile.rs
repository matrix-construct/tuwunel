use axum::extract::State;
use ruma::api::client::profile::replace_profile::v3::{Request, Response};
use tuwunel_core::{Err, Result};
use tuwunel_service::profile::Propagation;

use super::{owner_check, ping_presence};
use crate::{ClientIp, Ruma, utils::sender_is_guest};

/// # `PUT /_matrix/client/v3/profile/{user_id}`
///
/// Replaces the whole profile of a user, as per MSC4437.
///
/// Stored fields the request omits are deleted, so an empty object clears the
/// profile, while a request with no body is refused. A changed displayname or
/// avatar_url reaches every joined room, in one member event per room.
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		%client,
	),
)]
pub(crate) async fn replace_profile_route(
	State(services): State<crate::State>,
	ClientIp(client): ClientIp,
	body: Ruma<Request>,
) -> Result<Response> {
	// An absent body parses as an empty profile, which would clear every field;
	// a body that is valid JSON but not canonical also has no `json_body`.
	if body.json_body.is_none() && body.profile.iter().next().is_none() {
		return Err!(Request(NotJson("Replacing a profile needs a JSON object body.")));
	}

	if sender_is_guest(&services, &body).await {
		return Err!(Request(GuestAccessForbidden("Guests cannot replace a profile.")));
	}

	owner_check(&body, &body.user_id)?;

	let appservice = body.appservice_info.is_some();

	services
		.profile
		.replace_profile(&body.user_id, &body.profile, appservice, Propagation::All)
		.await?;

	ping_presence(&services, &body, &body.user_id, client).await?;

	Ok(Response {})
}
