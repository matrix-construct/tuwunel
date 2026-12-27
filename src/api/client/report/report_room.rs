use axum::extract::State;
use ruma::api::client::room::report_room;
use tuwunel_core::{Err, Result, info};

use super::{excerpt, report_message, shown_reason};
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
	let room_id = excerpt(body.room_id.as_str());
	let reason = shown_reason(&body.reason);

	info!(%sender_user, %room_id, %reason, "Received room report");

	if !services.state_cache.resident(&body.room_id).await {
		return Err!(Request(NotFound(
			"Room does not exist to us, no local users have joined at all"
		)));
	}

	let report = report_message("Room", sender_user, &reason, format_args!("Room ID: {room_id}"));

	services.admin.send_report(report).await;

	Ok(report_room::v3::Response {})
}
