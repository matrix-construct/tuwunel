use axum::extract::State;
use futures::StreamExt;
use ruma::{
	UserId,
	api::client::profile::{
		PropagateTo, delete_profile_field, get_profile,
		get_profile_field::{self, v3::Response as GetProfileFieldResponse},
		set_profile_field,
	},
	profile::{ProfileFieldName, ProfileFieldValue},
};
use tuwunel_core::{Err, Result, err, utils::BoolExt};
use tuwunel_service::{Services, presence::Ping, profile::Propagation};

use crate::{ClientIp, Ruma, RumaInline};

/// Resolve a `PropagateTo` request value against the server default.
///
/// MSC4466's `_Custom` variant is treated as the server default so
/// unknown values do not silently change behavior.
pub(super) fn resolve_propagation(propagate_to: &PropagateTo) -> Propagation {
	match propagate_to {
		| PropagateTo::Unchanged => Propagation::Unchanged,
		| PropagateTo::None => Propagation::None,
		| _ => Propagation::All,
	}
}

/// # `GET /_matrix/client/v3/profile/{userId}`
///
/// Returns the displayname, avatar_url, blurhash, and tz of the user.
///
/// - If user is on another server and we do not have a local copy already,
///   fetch profile over federation.
pub(crate) async fn get_profile_route(
	State(services): State<crate::State>,
	body: RumaInline<get_profile::v3::Request>,
) -> Result<get_profile::v3::Response> {
	shared_rooms_check(&services, &body, &body.user_id).await?;

	if !services.globals.user_is_local(&body.user_id) {
		services
			.profile
			.fetch_remote_profile(&body.user_id)
			.await?;
	}

	if !services.users.exists(&body.user_id).await {
		// Return 404 if this user doesn't exist and we couldn't fetch it over
		// federation
		return Err!(Request(NotFound("Profile was not found.")));
	}

	let response = services
		.profile
		.all_profile_keys(&body.user_id)
		.collect()
		.await;

	Ok(response)
}

/// # `GET /_matrix/client/v3/profile/{userId}/{field}`
///
/// Gets the profile key-value field of a user, as per MSC4133.
///
/// - If user is on another server and we do not have a local copy already fetch
///   `timezone` over federation
/// - An unset `displayname` or `avatar_url` is a 200 with the field omitted, as
///   before Matrix 1.16; other unset fields are a 404 per MSC4133.
pub(crate) async fn get_profile_field_route(
	State(services): State<crate::State>,
	body: RumaInline<get_profile_field::v3::Request>,
) -> Result<GetProfileFieldResponse> {
	shared_rooms_check(&services, &body, &body.user_id).await?;

	if !services.globals.user_is_local(&body.user_id) {
		services
			.profile
			.fetch_remote_profile(&body.user_id)
			.await?;
	}

	if !services.users.exists(&body.user_id).await {
		// Return 404 if this user doesn't exist and we couldn't fetch it over
		// federation
		return Err!(Request(NotFound("Profile was not found.")));
	}

	let legacy =
		matches!(body.field, ProfileFieldName::AvatarUrl | ProfileFieldName::DisplayName);

	let value = services
		.profile
		.profile_key(&body.user_id, &body.field)
		.await
		.map(Some)
		.or_else(|error| {
			(legacy && error.is_not_found())
				.then_some(None)
				.ok_or(error)
		})?
		.map(|value| ProfileFieldValue::new(body.field.as_str(), value))
		.transpose()
		.map_err(|_| {
			err!(Database(error!(
				user_id = %body.user_id,
				key = %body.field,
				"Invalid json in database profile value",
			)))
		})?;

	Ok(GetProfileFieldResponse { value })
}

/// # `PUT /_matrix/client/v3/profile/{user_id}/{field}`
///
/// Updates the profile key-value field of a user. Stabilized as part of
/// Matrix 1.16 (MSC4133); ruma's history block keeps the unstable
/// `uk.tcpip.msc4133` path mounted for older clients.
///
/// This also handles the avatar_url and displayname being updated.
pub(crate) async fn set_profile_field_route(
	State(services): State<crate::State>,
	ClientIp(client): ClientIp,
	body: Ruma<set_profile_field::v3::Request>,
) -> Result<set_profile_field::v3::Response> {
	let sender_user = body.sender_user();
	let field = body.value.field_name();

	field_check(&services, &body, &field).await?;

	if *sender_user != body.user_id
		&& !body
			.appservice_info
			.as_ref()
			.is_some_and(|registration| registration.is_user_match(&body.user_id))
	{
		return Err!(Request(Forbidden("You cannot update the profile of another user")));
	}

	let propagation = resolve_propagation(&body.propagate_to);

	services
		.profile
		.set_profile_keys(
			&body.user_id,
			&[(field, Some(body.value.value().into_owned()))],
			Some(propagation),
		)
		.await?;

	// Presence update
	let ping = Ping {
		device_id: body.sender_device.as_deref(),
		client_ip: Some(client),
		appservice: body.appservice_info.as_ref(),
		..Default::default()
	};

	services
		.presence
		.maybe_ping_presence(&body.user_id, ping)
		.await?;

	Ok(set_profile_field::v3::Response {})
}

/// # `DELETE /_matrix/client/v3/profile/{user_id}/{field}`
///
/// Deletes the profile key-value field of a user, as per MSC4133.
///
/// This also handles the avatar_url and displayname being updated.
pub(crate) async fn delete_profile_field_route(
	State(services): State<crate::State>,
	ClientIp(client): ClientIp,
	body: Ruma<delete_profile_field::v3::Request>,
) -> Result<delete_profile_field::v3::Response> {
	let sender_user = body.sender_user();

	field_check(&services, &body, &body.field).await?;

	if *sender_user != body.user_id
		&& !body
			.appservice_info
			.as_ref()
			.is_some_and(|registration| registration.is_user_match(&body.user_id))
	{
		return Err!(Request(Forbidden("You cannot update the profile of another user")));
	}

	let propagation = resolve_propagation(&body.propagate_to);

	services
		.profile
		.set_profile_keys(&body.user_id, &[(body.field.clone(), None)], Some(propagation))
		.await?;

	// Presence update
	let ping = Ping {
		device_id: body.sender_device.as_deref(),
		client_ip: Some(client),
		appservice: body.appservice_info.as_ref(),
		..Default::default()
	};

	services
		.presence
		.maybe_ping_presence(&body.user_id, ping)
		.await?;

	Ok(delete_profile_field::v3::Response {})
}

/// Refuses a profile read withheld by
/// `profile.limit_requests_to_users_who_share_rooms`.
///
/// Appservices and a user reading their own profile are exempt. The refusal
/// precedes the existence check, so it discloses nothing about the profile.
async fn shared_rooms_check<T, const ADMIN: bool, const BOXED: bool>(
	services: &Services,
	body: &Ruma<T, ADMIN, BOXED>,
	user_id: &UserId,
) -> Result
where
	T: Sync,
{
	if services
		.config
		.profile
		.limit_requests_to_users_who_share_rooms
		.is_false()
		|| body.appservice_info.is_some()
	{
		return Ok(());
	}

	let visible = match body.sender_user.as_deref() {
		| None => false,
		| Some(sender_user) if sender_user == user_id => true,
		| Some(sender_user) =>
			services
				.state_cache
				.user_sees_user(sender_user, user_id)
				.await,
	};

	visible
		.into_option()
		.ok_or_else(|| err!(Request(Forbidden("Profile isn't available."))))
}

/// Refuses a profile field change withheld by `profile.enable_set_displayname`
/// or `profile.enable_set_avatar_url`.
///
/// The profile service's `may_set_field` decides which fields are gated and who
/// is exempt.
async fn field_check<T>(services: &Services, body: &Ruma<T>, field: &ProfileFieldName) -> Result
where
	T: Sync,
{
	let appservice = body.appservice_info.is_some();
	let is_admin = || services.admin.user_is_admin(body.sender_user());

	if services
		.profile
		.may_set_field(field, appservice, is_admin)
		.await
	{
		return Ok(());
	}

	Err!(Request(Forbidden("Setting the {field} field has been disabled.")))
}
