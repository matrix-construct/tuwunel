use axum::extract::State;
use futures::{StreamExt, TryFutureExt, pin_mut};
use ruma::{
	EventId, RoomAliasId, RoomId, UserId,
	api::client::room::report_content,
	events::{
		StateEventType,
		room::{create::RoomCreateEventContent, message::RoomMessageEventContent},
	},
	room::RoomType,
};
use serde::Deserialize;
use tuwunel_core::{
	Err, Result, debug_error, info,
	utils::{BoolExt, string::single_line},
};
use tuwunel_matrix::{Event, pdu::PduEvent};
use tuwunel_service::Services;

use super::{excerpt, report_message, shown_reason};
use crate::{ClientIp, Ruma};

#[cfg(test)]
mod tests;

struct Report<'a> {
	reporter: &'a UserId,
	reason: &'a str,
	event_id: &'a EventId,
	room_id: &'a RoomId,
	room_type: &'a str,
	room_alias: Option<&'a RoomAliasId>,
	body: Option<&'a str>,
	sender: &'a UserId,
	sender_is_local: bool,
}

#[derive(Deserialize)]
struct Content {
	body: Option<String>,
}

/// # `POST /_matrix/client/v3/rooms/{roomId}/report/{eventId}`
///
/// Reports an inappropriate event to homeserver admins
#[tracing::instrument(skip_all, fields(%client), name = "report_event")]
pub(crate) async fn report_event_route(
	State(services): State<crate::State>,
	ClientIp(client): ClientIp,
	body: Ruma<report_content::v3::Request>,
) -> Result<report_content::v3::Response> {
	let sender_user = body.sender_user();
	let reason = shown_reason(body.reason.as_deref().unwrap_or(""));

	info!(
		%sender_user,
		room_id = %excerpt(body.room_id.as_str()),
		event_id = %excerpt(body.event_id.as_str()),
		%reason,
		"Received event report"
	);

	let Some(pdu) = reportable_event(&services, sender_user, &body.room_id, &body.event_id).await
	else {
		return Err!(Request(NotFound(
			"The event was not found or you are not joined to the room."
		)));
	};

	let room_type = services
		.state_accessor
		.room_state_get_content(&pdu.room_id, &StateEventType::RoomCreate, "")
		.map_ok(|content: RoomCreateEventContent| content.room_type)
		.inspect_err(|error| debug_error!(%error, "Failed to read reported room type"))
		.await;

	let room_type = room_type
		.as_ref()
		.map(|kind| kind.as_ref().map_or("regular", RoomType::as_str))
		.unwrap_or("unavailable");

	let body = pdu
		.get_content()
		.ok()
		.and_then(|content: Content| content.body);

	let report = {
		let aliases = services
			.alias
			.local_aliases_for_room(&pdu.room_id);

		pin_mut!(aliases);
		let room_alias = aliases.next().await;

		format_report(&Report {
			reporter: sender_user,
			reason: &reason,
			event_id: &pdu.event_id,
			room_id: &pdu.room_id,
			room_type,
			room_alias,
			body: body.as_deref(),
			sender: &pdu.sender,
			sender_is_local: services.globals.user_is_local(&pdu.sender),
		})
	};

	services.admin.send_report(report).await;

	Ok(report_content::v3::Response {})
}

/// Returns the event if the user may report it: it is in the room they name,
/// and they have joined that room.
///
/// Membership comes first, so the time an outsider waits does not depend on
/// whether this server holds the event.
#[tracing::instrument(level = "debug", skip_all)]
async fn reportable_event(
	services: &Services,
	user_id: &UserId,
	room_id: &RoomId,
	event_id: &EventId,
) -> Option<PduEvent> {
	services
		.state_cache
		.is_joined(user_id, room_id)
		.await
		.then_async(async || services.timeline.get_pdu(event_id).await.ok())
		.await
		.flatten()
		.filter(|pdu| pdu.room_id == room_id)
}

fn format_report(report: &Report<'_>) -> RoomMessageEventContent {
	let event_id = single_line(report.event_id.as_str());
	let room_alias = report
		.room_alias
		.map_or("none", RoomAliasId::as_str);

	let (redact_hint, redact_id) = if report.sender_is_local {
		("\n\nTo redact it: !admin users redact-event ", event_id.as_ref())
	} else {
		("", "")
	};

	let details = format_args!(
		"Event ID: {}\nRoom ID: {}\nRoom Type: {}\nRoom Alias: {}\nSent By: {}\nMessage: {}{}{}",
		event_id,
		single_line(report.room_id.as_str()),
		excerpt(report.room_type),
		excerpt(room_alias),
		single_line(report.sender.as_str()),
		excerpt(report.body.unwrap_or("unavailable")),
		redact_hint,
		redact_id,
	);

	report_message("Event", report.reporter, report.reason, details)
}
