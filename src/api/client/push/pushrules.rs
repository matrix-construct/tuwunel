use axum::extract::State;
use ruma::api::client::push::get_pushrules_all::v3::{Request, Response};
use tuwunel_core::Result;

use crate::RumaInline;

/// # `GET /_matrix/client/r0/pushrules/`
///
/// Retrieves the push rules event for this user.
pub(crate) async fn get_pushrules_all_route(
	State(services): State<crate::State>,
	body: RumaInline<Request>,
) -> Result<Response> {
	let global = services
		.account_data
		.current_push_rules(body.sender_user())
		.await?;

	Ok(Response { global })
}
