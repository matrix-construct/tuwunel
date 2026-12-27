use axum::extract::State;
use ruma::{CanonicalJsonValue, api::client::room::report_room};
use tuwunel_core::{Err, Result, info};

use super::{excerpt, report_message, shown_reason};
use crate::{ClientIp, Ruma};

/// # `POST /_matrix/client/v3/rooms/{roomId}/report`
///
/// Reports an abusive room to homeserver admins.
///
/// Any room is accepted, since a user may meet one through an invite or a
/// directory. The answer never tells whether this server knows the room.
#[tracing::instrument(skip_all, fields(%client), name = "report_room")]
pub(crate) async fn report_room_route(
	State(services): State<crate::State>,
	ClientIp(client): ClientIp,
	body: Ruma<report_room::v3::Request>,
) -> Result<report_room::v3::Response> {
	// Ruma reads a missing reason as an empty one, for clients of Matrix 1.13.
	let lacks_reason = body
		.json_body
		.as_ref()
		.and_then(CanonicalJsonValue::as_object)
		.is_some_and(|content| !content.contains_key("reason"));

	if lacks_reason {
		return Err!(Request(BadJson("The report has no reason, which may be empty.")));
	}

	let sender_user = body.sender_user();
	let room_id = excerpt(body.room_id.as_str());
	let reason = shown_reason(&body.reason);

	info!(%sender_user, %room_id, %reason, "Received room report");

	let note = if services.state_cache.resident(&body.room_id).await {
		""
	} else {
		"\nNo local user has joined this room."
	};

	let report =
		report_message("Room", sender_user, &reason, format_args!("Room ID: {room_id}{note}"));

	services.admin.send_report(report).await;

	Ok(report_room::v3::Response {})
}
