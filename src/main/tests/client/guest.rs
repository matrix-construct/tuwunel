//! Guest accounts, registered over the client API.
//!
//! Only a binary declaring it by path compiles it, and boots its server with
//! `registration.guests.enable`.

use serde_json::json;
use tuwunel_core::{Err, Result, ruma::OwnedUserId};
use tuwunel_service::Services;

use super::client::{accepted, field};

/// Registers a guest, and returns its ID and access token.
///
/// The account must read as a guest, or a test of what guests may not do would
/// pass for the wrong reason.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn register_guest(
	services: &Services,
	base: &str,
) -> Result<(OwnedUserId, String)> {
	let response = services
		.client
		.clients
		.default
		.post(format!("{base}/_matrix/client/v3/register?kind=guest"))
		.json(&json!({}))
		.send()
		.await?;

	let body = accepted(response).await?;
	let user_id: OwnedUserId = field(&body, "user_id")?.try_into()?;

	if !services.users.is_guest(&user_id).await {
		return Err!("a guest registration made no guest");
	}

	let token = field(&body, "access_token")?.to_owned();

	Ok((user_id, token))
}
