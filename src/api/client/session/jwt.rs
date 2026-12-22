use ruma::{
	OwnedUserId,
	api::client::session::login::v3::{Request, Token},
};
use tuwunel_core::{Err, Result};
use tuwunel_service::Services;

use crate::{Ruma, router::validate_user};

pub(super) async fn handle_login(
	services: &Services,
	_body: &Ruma<Request>,
	info: &Token,
) -> Result<OwnedUserId> {
	let user_id = validate_user(services, &info.token)?;

	if services.config.jwt.register_user {
		services
			.users
			.create_if_absent(&user_id, Some("*"), Some("jwt"))
			.await?;

		return Ok(user_id);
	}

	if !services.users.exists(&user_id).await {
		return Err!(Request(NotFound("User {user_id} is not registered on this server.")));
	}

	Ok(user_id)
}
