use axum::extract::State;
use ruma::api::client::typing::create_typing_event;
use tuwunel_core::{Err, Result, utils, utils::math::Tried};

use crate::{ClientIp, RumaInline, utils::ping_presence};

/// # `PUT /_matrix/client/r0/rooms/{roomId}/typing/{userId}`
///
/// Sets the typing state of the sender user.
pub(crate) async fn create_typing_event_route(
	State(services): State<crate::State>,
	ClientIp(client): ClientIp,
	body: RumaInline<create_typing_event::v3::Request>,
) -> Result<create_typing_event::v3::Response> {
	use create_typing_event::v3::Typing;
	let sender_user = body.sender_user();

	if sender_user != body.user_id && body.appservice_info.is_none() {
		return Err!(Request(Forbidden("You cannot update typing status of other users.")));
	}

	if !services
		.state_cache
		.is_joined(sender_user, &body.room_id)
		.await
	{
		return Err!(Request(Forbidden("You are not in this room.")));
	}

	match body.state {
		| Typing::Yes(info) => {
			let timeout = info
				.timeout
				.as_millis()
				.try_into()
				.unwrap_or(u64::MAX);

			let minimum = services
				.server
				.config
				.typing
				.client_timeout_min_s
				.try_mul(1000)?;

			let maximum = services
				.server
				.config
				.typing
				.client_timeout_max_s
				.try_mul(1000)?;

			let duration = Ord::clamp(timeout, minimum, maximum);

			services
				.typing
				.typing_add(
					sender_user,
					&body.room_id,
					utils::millis_since_unix_epoch()
						.checked_add(duration)
						.expect("user typing timeout should not get this high"),
				)
				.await?;
		},
		| _ => {
			services
				.typing
				.typing_remove(sender_user, &body.room_id)
				.await?;
		},
	}

	ping_presence(&services, &body, &body.user_id, client).await?;

	Ok(create_typing_event::v3::Response {})
}
