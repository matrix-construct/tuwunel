use axum::extract::State;
use futures::{TryFutureExt, future::join};
use ruma::api::client::room::get_room_event;
use tuwunel_core::{
	Err, Result, err,
	result::IsErrOr,
	utils::{BoolExt, FutureBoolExt, TryFutureExtExt, future::OptionFutureExt},
};
use tuwunel_matrix::{Event, Pdu};

use crate::{RumaInline, is_ignored_pdu, with_membership};

/// # `GET /_matrix/client/r0/rooms/{roomId}/event/{eventId}`
///
/// Gets a single event.
pub(crate) async fn get_room_event_route(
	State(services): State<crate::State>,
	body: RumaInline<get_room_event::v3::Request>,
) -> Result<get_room_event::v3::Response> {
	let requester = body.requester();
	let sender_user = requester.user_id;
	let event_id = &body.event_id;
	let room_id = &body.room_id;

	let event = services
		.timeline
		.get_pdu(event_id)
		.map_err(|_| err!(Request(NotFound("Event {} not found.", event_id))));

	let retained_event = body
		.include_unredacted_content
		.then_async(async || {
			let is_admin = services.admin.user_is_admin(sender_user);

			let can_redact = services
				.config
				.rooms
				.redaction
				.allow_room_admins_to_request_unredacted_events
				.then_async(|| {
					services
						.state_accessor
						.get_power_levels(room_id)
						.map_ok_or(false, |power_levels| {
							power_levels.for_user(sender_user) >= power_levels.redact
						})
				})
				.unwrap_or(false);

			if is_admin.or(can_redact).await {
				services
					.retention
					.get_original_pdu(event_id)
					.await
					.map_err(|_| err!(Request(NotFound("Event {} not found.", event_id))))
			} else {
				Err!(Request(Forbidden("You are not allowed to see the original event")))
			}
		});

	let (event, retained_event) = join(event, retained_event).await;

	let event: Result<Pdu> = retained_event
		.filter(|_| event.as_ref().is_err_or(Event::is_redacted))
		.unwrap_or(event);

	let event = event?;

	if event.room_id() != room_id
		|| !services
			.state_accessor
			.user_can_see_event(sender_user, &event)
			.await
	{
		return Err!(Request(NotFound("Event not found.")));
	}

	if is_ignored_pdu(&services, &event, sender_user).await {
		return Err!(HttpJson(NOT_FOUND, {
			"errcode": "M_SENDER_IGNORED",
			"error": "You have ignored the user that sent this event",
			"sender": event.sender().as_str(),
		}));
	}

	debug_assert!(event.event_id() == event_id, "Fetched PDU must match requested");

	let event = services
		.sticky
		.strip_unaccepted(event)
		.await
		.served_to(Some(requester));

	let encrypted = services
		.state_accessor
		.is_encrypted_room(room_id)
		.await;

	let event = with_membership(&services, event, sender_user, encrypted).await;
	let event = services
		.pdu_metadata
		.bundle_aggregations(requester, event)
		.await;

	Ok(get_room_event::v3::Response { event: event.into_format() })
}
