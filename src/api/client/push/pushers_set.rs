use axum::extract::State;
use ruma::api::client::push::set_pusher::v3::{Request, Response};
use tuwunel_core::Result;

use crate::Ruma;

/// # `POST /_matrix/client/r0/pushers/set`
///
/// Adds, replaces or deletes one of the sender's pushers.
///
/// Adding one without `append` deletes other users' pushers of the same
/// pushkey, app and kind. Web Push defers deletion until registration succeeds
/// and answers `201 Created` when the pusher awaits activation.
pub(crate) async fn set_pushers_route(
	State(services): State<crate::State>,
	body: Ruma<Request>,
) -> Result<Response> {
	let sender_user = body.sender_user();
	let created = services
		.pusher
		.set_pusher(sender_user, body.sender_device()?, &body.action)
		.await?;

	Ok(Response { created })
}
