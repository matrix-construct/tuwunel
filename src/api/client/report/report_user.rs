use axum::extract::State;
use ruma::api::client::reporting::report_user;
use tuwunel_core::{Result, info};

use super::{excerpt, report_message, shown_reason};
use crate::{ClientIp, Ruma};

/// # `POST /_matrix/client/v3/users/{userId}/report`
///
/// Reports an inappropriate user to homeserver admins (MSC4260).
///
/// Any user is accepted, those of other servers included. The answer never
/// tells whether a local account exists (MSC4277).
#[tracing::instrument(skip_all, fields(%client), name = "report_user")]
pub(crate) async fn report_user_route(
	State(services): State<crate::State>,
	ClientIp(client): ClientIp,
	body: Ruma<report_user::v3::Request>,
) -> Result<report_user::v3::Response> {
	let sender_user = body.sender_user();
	let target_user = excerpt(body.user_id.as_str());
	let reason = shown_reason(&body.reason);

	info!(%sender_user, %target_user, %reason, "Received user report");

	let absent = services.globals.user_is_local(&body.user_id)
		&& !services.users.exists(&body.user_id).await;

	let note = if absent {
		"\nNo account with this ID exists here."
	} else {
		""
	};

	let report = report_message(
		"User",
		sender_user,
		&reason,
		format_args!("Reported User ID: {target_user}{note}"),
	);

	services.admin.send_report(report).await;

	Ok(report_user::v3::Response {})
}
