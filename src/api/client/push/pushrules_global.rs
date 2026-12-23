use axum::extract::State;
use ruma::api::client::push::get_pushrules_global_scope::v3::{Request, Response};
use tuwunel_core::Result;

use crate::RumaInline;

/// # `GET /_matrix/client/r0/pushrules/global/`
///
/// Retrieves the push rules event for this user.
///
/// This appears to be the exact same as `GET /_matrix/client/r0/pushrules/`.
pub(crate) async fn get_pushrules_global_route(
	State(services): State<crate::State>,
	body: RumaInline<Request>,
) -> Result<Response> {
	let global = services
		.account_data
		.current_push_rules(body.sender_user())
		.await?;

	Ok(Response { global })
}
