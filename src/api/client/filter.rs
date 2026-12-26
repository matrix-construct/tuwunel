use axum::extract::State;
use ruma::api::client::filter::{create_filter, get_filter};
use tuwunel_core::{Result, err};

use crate::{
	Ruma, RumaInline,
	utils::{assert_account_data_owner, normalize_profile_fields},
};

/// # `GET /_matrix/client/r0/user/{userId}/filter/{filterId}`
///
/// Loads a filter that was previously created.
///
/// - A user can only access their own filters
pub(crate) async fn get_filter_route(
	State(services): State<crate::State>,
	body: RumaInline<get_filter::v3::Request>,
) -> Result<get_filter::v3::Response> {
	assert_account_data_owner(
		body.sender_user(),
		&body.user_id,
		body.appservice_info.as_ref(),
		"You cannot get filters of other users.",
	)?;

	services
		.users
		.get_filter(&body.user_id, &body.filter_id)
		.await
		.map(get_filter::v3::Response::new)
		.map_err(|_| err!(Request(NotFound("Filter not found."))))
}

/// # `POST /_matrix/client/r0/user/{userId}/filter`
///
/// Creates a new filter to be used by other endpoints.
pub(crate) async fn create_filter_route(
	State(services): State<crate::State>,
	body: Ruma<create_filter::v3::Request>,
) -> Result<create_filter::v3::Response> {
	assert_account_data_owner(
		body.sender_user(),
		&body.user_id,
		body.appservice_info.as_ref(),
		"You cannot create filters for other users.",
	)?;

	services
		.profile
		.check_requested_fields(&body.filter.profile_fields.ids)?;

	let filter = normalize_profile_fields(body.body.filter);
	let filter_id = services
		.users
		.create_filter(&body.body.user_id, &filter);

	Ok(create_filter::v3::Response::new(filter_id))
}
