mod delete_profile_field;
mod get_profile;
mod get_profile_field;
mod replace_profile;
mod set_profile_field;

use std::net::IpAddr;

use ruma::{UserId, api::client::profile::PropagateTo, profile::ProfileFieldName};
use tuwunel_core::{Err, Error, Result, err, utils::BoolExt};
use tuwunel_service::{Services, presence::Ping, profile::Propagation};

pub(crate) use self::{
	delete_profile_field::delete_profile_field_route, get_profile::get_profile_route,
	get_profile_field::get_profile_field_route, replace_profile::replace_profile_route,
	set_profile_field::set_profile_field_route,
};
use crate::{Ruma, utils::sender_is_guest};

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

/// Reports a stored profile value that no longer parses, and logs it.
///
/// Kept in this module so the log keeps the target it had before the routes
/// moved into their own files.
fn invalid_value(user_id: &UserId, field: &ProfileFieldName) -> Error {
	err!(Database(error!(
		%user_id,
		key = %field,
		"Invalid json in database profile value",
	)))
}

/// Refuses a profile field change withheld from guests, or by
/// `profile.enable_set_displayname` or `profile.enable_set_avatar_url`.
///
/// The profile service's `may_set_field` decides which fields are gated and who
/// is exempt.
async fn field_check<T>(services: &Services, body: &Ruma<T>, field: &ProfileFieldName) -> Result
where
	T: Sync,
{
	if *field != ProfileFieldName::DisplayName && is_limited_guest(services, body).await {
		return Err!(Request(GuestAccessForbidden("Guests can only change their display name.")));
	}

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

/// Whether the sender is a guest, who may change no profile field but the
/// display name.
///
/// The limit holds only while guest registration is on: the guest test also
/// matches ordinary accounts that have no password, and a server without
/// guests has no reason to limit those.
pub(super) async fn is_limited_guest<T, const ADMIN: bool, const BOXED: bool>(
	services: &Services,
	body: &Ruma<T, ADMIN, BOXED>,
) -> bool
where
	T: Sync,
{
	services.config.registration.guests.enable && sender_is_guest(services, body).await
}

/// Refuses a write to another user's profile.
///
/// An appservice may write the profile of any user in its namespace.
fn owner_check<T>(body: &Ruma<T>, user_id: &UserId) -> Result {
	let owner = body.sender_user() == user_id
		|| body
			.appservice_info
			.as_ref()
			.is_some_and(|registration| registration.is_user_match(user_id));

	owner
		.into_option()
		.ok_or_else(|| err!(Request(Forbidden("You cannot update the profile of another user"))))
}

/// Counts a profile write toward the user's presence.
///
/// The presence service decides whether the write counts, so an appservice's
/// write on the user's behalf does not.
async fn ping_presence<T>(
	services: &Services,
	body: &Ruma<T>,
	user_id: &UserId,
	client: IpAddr,
) -> Result
where
	T: Sync,
{
	let ping = Ping {
		device_id: body.sender_device.as_deref(),
		client_ip: Some(client),
		appservice: body.appservice_info.as_ref(),
		..Default::default()
	};

	services
		.presence
		.maybe_ping_presence(user_id, ping)
		.await
}
