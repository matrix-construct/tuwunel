use axum::extract::State;
use ruma::api::client::room::report_room;
use tuwunel_core::{Err, Result, info};

use super::{REASON_MAX_LEN, excerpt, report_message};
use crate::{ClientIp, Ruma};

/// # `POST /_matrix/client/v3/rooms/{roomId}/report`
///
/// Reports an abusive room to homeserver admins
#[tracing::instrument(skip_all, fields(%client), name = "report_room")]
pub(crate) async fn report_room_route(
	State(services): State<crate::State>,
	ClientIp(client): ClientIp,
	body: Ruma<report_room::v3::Request>,
) -> Result<report_room::v3::Response> {
	let sender_user = body.sender_user();

	info!(
		"Received room report by user {sender_user} for room {} with reason: \"{}\"",
		body.room_id, body.reason,
	);

	if body.reason.len() > REASON_MAX_LEN {
		return Err!(Request(InvalidParam(
			"Reason too long, should be {REASON_MAX_LEN} characters or fewer"
		)));
	}

	if !services.state_cache.resident(&body.room_id).await {
		return Err!(Request(NotFound(
			"Room does not exist to us, no local users have joined at all"
		)));
	}

	let room_id = excerpt(body.room_id.as_str());
	let report =
		report_message("Room", sender_user, &body.reason, format_args!("Room ID: {room_id}"));

	services.admin.send_report(report).await;

	Ok(report_room::v3::Response {})
}
