use axum::extract::State;
use synapse_admin_api::mas::reactivate_user::{Request, Response};
use tuwunel_core::Result;

use super::{Mas, existing_user};
use crate::Ruma;

/// # `POST /_synapse/mas/reactivate_user`
pub(crate) async fn reactivate_user_route(
	_mas: Mas,
	State(services): State<crate::State>,
	body: Ruma<Request>,
) -> Result<Response> {
	let user_id = existing_user(services, &body.localpart).await?;

	services
		.users
		.reactivate_account(&user_id)
		.await?;

	Ok(Response::new())
}
