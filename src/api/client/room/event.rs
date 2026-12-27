use axum::extract::State;
use futures::TryFutureExt;
use ruma::{EventId, RoomId, UserId, api::client::room::get_room_event};
use tuwunel_core::{
	Err, Result, err,
	utils::{BoolExt, FutureBoolExt, TryFutureExtExt, future::OptionFutureExt},
};
use tuwunel_matrix::{Event, Pdu};
use tuwunel_service::Services;

use crate::{RumaInline, utils::check_ignored_pdu, with_membership};

/// # `GET /_matrix/client/r0/rooms/{roomId}/event/{eventId}`
///
/// Gets a single event.
///
/// Only an event the room's timeline holds is served. One stored outside it is
/// not found, whether it is state received at a join or was soft-failed,
/// rejected or never evaluated.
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
		.get_non_outlier_pdu(event_id)
		.map_err(|_| err!(Request(NotFound("Event not found."))))
		.await?;

	if event.room_id() != room_id
		|| !services
			.state_accessor
			.user_can_see_event(sender_user, &event)
			.await
	{
		return Err!(Request(NotFound("Event not found.")));
	}

	check_ignored_pdu(&services, &event, sender_user).await?;

	let wants_original = body.include_unredacted_content && event.is_redacted();
	let event = wants_original
		.then_async(|| original_event(&services, sender_user, room_id, event_id))
		.await
		.transpose()?
		.unwrap_or(event);

	debug_assert!(event.event_id() == event_id, "Fetched PDU must match requested");

	let event = event.served_to(Some(requester));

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

/// Reads the retained original of a redacted event for a moderator (MSC2815).
///
/// A server administrator may read it, as may a user at the room's redact level
/// where the configuration allows that; anyone else is refused. The refusal
/// tells the user that the event exists, so the caller first checks that they
/// may see it. A user who ignores the sender is refused a sticky original of
/// any type, though the redacted event may be of a type still served to them.
///
/// An original that is not stored is answered as deleted. That includes one
/// that never arrived, as when the event came already redacted, since the
/// stored rows do not tell the two apart. One that cannot be read is a server
/// error.
#[tracing::instrument(level = "debug", skip_all)]
async fn original_event(
	services: &Services,
	sender_user: &UserId,
	room_id: &RoomId,
	event_id: &EventId,
) -> Result<Pdu> {
	let is_admin = services.admin.user_is_admin(sender_user);

	let at_redact_level = || {
		services
			.state_accessor
			.get_power_levels(room_id)
			.map_ok_or(false, |power_levels| {
				power_levels.for_user(sender_user) >= power_levels.redact
			})
	};

	let can_redact = services
		.config
		.rooms
		.redaction
		.allow_room_admins_to_request_unredacted_events
		.then_async(at_redact_level)
		.unwrap_or(false);

	if !is_admin.or(can_redact).await {
		return Err!(Request(Forbidden("You are not allowed to see the original event")));
	}

	let original = services
		.retention
		.get_original_pdu(event_id)
		.map_err(|error| match error.is_missing() {
			| true => err!(Request(UnstableUnredactedContentDeleted(
				"The original content of this event is not stored on this server."
			))),
			| false => err!(Database(error!(
				%event_id,
				%error,
				"The retained original of an event cannot be read."
			))),
		})
		.await?;

	// Redaction drops the sticky field this check reads.
	check_ignored_pdu(services, &original, sender_user).await?;

	Ok(original)
}
