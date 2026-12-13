use axum::extract::State;
use ruma::api::client::push::ack_pusher::unstable::{Request, Response};
use tuwunel_core::Result;

use crate::Ruma;

/// # `POST /_matrix/client/unstable/org.matrix.msc4174/pushers/ack`
///
/// Activates the sender's Web Push pusher that was pushed this token.
///
/// Only a client receiving pushes at the pusher's subscription could decrypt
/// the token, so posting it back proves the subscription works.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn ack_pusher_route(
	State(services): State<crate::State>,
	body: Ruma<Request>,
) -> Result<Response> {
	services
		.pusher
		.ack_pusher(body.sender_user(), &body.app_id, &body.ack_token)
		.await?;

	Ok(Response {})
}
