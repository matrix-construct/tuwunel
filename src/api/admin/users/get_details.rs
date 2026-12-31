use axum::extract::State;
use synapse_admin_api::users::get_details::v2 as get_details;
use tuwunel_core::Result;

use super::user_details;
use crate::{Ruma, require_admin, require_local_user};

/// # `GET /_synapse/admin/v2/users/{user_id}`
pub(crate) async fn admin_get_details_route(
	State(services): State<crate::State>,
	body: Ruma<get_details::Request>,
) -> Result<get_details::Response> {
	require_admin(&services, body.sender_user()).await?;
	require_local_user(services, &body.user_id).await?;

	let details = user_details(services, &body.user_id).await;

	Ok(get_details::Response::new(details))
}
