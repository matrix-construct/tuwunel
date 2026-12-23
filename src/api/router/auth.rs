pub(crate) mod admin;
mod appservice;
mod dispatch;
#[cfg(feature = "jwt_login")]
pub(crate) mod jwt;
mod server;
mod transaction;
mod uiaa;

use std::{any::TypeId, fmt::Debug, time::SystemTime};

use axum::RequestPartsExt;
use axum_extra::{
	TypedHeader,
	headers::{Authorization, authorization::Bearer},
};
use futures::{
	FutureExt, TryFutureExt,
	future::{select_ok, try_join},
	pin_mut,
};
use ruma::{
	CanonicalJsonValue, OwnedDeviceId, OwnedServerName, OwnedUserId,
	api::client::{
		account::{
			add_3pid::v3::Request as Add3pidRequest,
			delete_3pid::v3::Request as Delete3pidRequest,
		},
		directory::get_public_rooms,
		knock::knock_room,
		membership::{
			ban_user, invite_user, join_room_by_id, join_room_by_id_or_alias, kick_user,
			unban_user,
		},
		profile::{
			delete_profile_field, get_profile, get_profile_field,
			replace_profile::v3::Request as ReplaceProfileRequest, set_profile_field,
		},
		room::{create_room, upgrade_room},
		session::{
			logout::v3::Request as LogoutRequest, logout_all::v3::Request as LogoutAllRequest,
		},
	},
};
use tuwunel_core::{Err, Result, debug, utils::deadline_has_passed};
use tuwunel_service::{Services, appservice::RegistrationInfo};

pub(super) use self::dispatch::{AuthDispatch, Scheme};
pub use self::uiaa::auth_uiaa;
use super::request::Request;

pub(super) enum Token {
	Appservice(Box<RegistrationInfo>),
	User((OwnedUserId, OwnedDeviceId, Option<SystemTime>)),
	Expired,
	Invalid,
	None,
}

#[derive(Debug, Default)]
pub(super) struct Auth {
	pub(super) origin: Option<OwnedServerName>,
	pub(super) sender_user: Option<OwnedUserId>,
	pub(super) sender_device: Option<OwnedDeviceId>,
	pub(super) appservice_info: Option<RegistrationInfo>,
	pub(super) _expires_at: Option<SystemTime>,
}

#[tracing::instrument(level = "trace", skip_all, err(level = "debug"))]
pub(super) async fn auth<A: AuthDispatch>(
	services: &Services,
	request: &mut Request,
	json_body: Option<&CanonicalJsonValue>,
	route: TypeId,
) -> Result<Auth> {
	let bearer: Option<TypedHeader<Authorization<Bearer>>> =
		request.parts.extract().await.unwrap_or(None);

	// MSC4127: the `access_token` query parameter is not a token transport.
	let access_token = bearer
		.as_ref()
		.map(|TypedHeader(Authorization(bearer))| bearer.token());

	// An expired token can still sign out, so a client can end a session it cannot resume.
	let token = match find_token(services, access_token).await? {
		| Token::User((user_id, device_id, expires_at))
			if deadline_has_passed(expires_at) && !is_logout(route) =>
		{
			debug!(%user_id, %device_id, "Access token has expired.");
			Token::Expired
		},

		| token => token,
	};

	if A::SCHEME == Scheme::None {
		check_auth_still_required(services, &token, route)?;
	}

	let auth = A::dispatch(services, request, json_body, token, route).await?;

	try_join(
		locked_account_check(services, &auth, route),
		suspended_account_check(services, &auth, route),
	)
	.await?;

	Ok(auth)
}

fn is_logout(route: TypeId) -> bool {
	route == TypeId::of::<LogoutRequest>() || route == TypeId::of::<LogoutAllRequest>()
}

/// MSC3939: 401 `M_USER_LOCKED` for locked accounts; logout endpoints
/// bypass. `soft_logout: true` is emitted by ruma for this errcode.
#[inline(never)]
async fn locked_account_check(services: &Services, auth: &Auth, route: TypeId) -> Result {
	let Some(user_id) = auth.sender_user.as_deref() else {
		return Ok(());
	};

	if is_logout(route) {
		return Ok(());
	}

	services.users.locked_check(user_id).await
}

/// MSC3823: 403 `M_USER_SUSPENDED` on membership, room create/upgrade,
/// profile, and contact add/remove routes.
///
/// The spec recommends permitting a contact add while suspended only where a
/// changelog of contact information is kept; none is kept, so add is refused
/// along with remove. Companion checks: self-redaction and self-leave
/// carve-outs in the /send, /redact, and /state handlers, and the admin-channel
/// carve-out in /send; propagation in the profile service.
#[inline(never)]
async fn suspended_account_check(services: &Services, auth: &Auth, route: TypeId) -> Result {
	let Some(user_id) = auth.sender_user.as_deref() else {
		return Ok(());
	};

	let blocked = route == TypeId::of::<join_room_by_id::v3::Request>()
		|| route == TypeId::of::<join_room_by_id_or_alias::v3::Request>()
		|| route == TypeId::of::<invite_user::v3::Request>()
		|| route == TypeId::of::<knock_room::v3::Request>()
		|| route == TypeId::of::<kick_user::v3::Request>()
		|| route == TypeId::of::<ban_user::v3::Request>()
		|| route == TypeId::of::<unban_user::v3::Request>()
		|| route == TypeId::of::<create_room::v3::Request>()
		|| route == TypeId::of::<upgrade_room::v3::Request>()
		|| route == TypeId::of::<Add3pidRequest>()
		|| route == TypeId::of::<Delete3pidRequest>()
		|| route == TypeId::of::<set_profile_field::v3::Request>()
		|| route == TypeId::of::<delete_profile_field::v3::Request>()
		|| route == TypeId::of::<ReplaceProfileRequest>();

	if !blocked || !services.users.is_suspended(user_id).await {
		return Ok(());
	}

	Err!(Request(UserSuspended("Account is suspended.")))
}

#[inline(never)]
fn check_auth_still_required(services: &Services, token: &Token, route: TypeId) -> Result {
	let is_profile = route == TypeId::of::<get_profile::v3::Request>()
		|| route == TypeId::of::<get_profile_field::v3::Request>();

	let is_public_rooms = route == TypeId::of::<get_public_rooms::v3::Request>();

	if (is_profile && services.server.config.profile.require_auth)
		|| (is_public_rooms
			&& !services
				.server
				.config
				.directory
				.rooms
				.allow_without_auth)
	{
		match token {
			| Token::Appservice(_) | Token::User(_) => Ok(()),
			| Token::None | Token::Expired | Token::Invalid =>
				Err!(Request(MissingToken("Missing or invalid access token."))),
		}
	} else {
		Ok(())
	}
}

async fn find_token(services: &Services, token: Option<&str>) -> Result<Token> {
	let Some(token) = token else {
		return Ok(Token::None);
	};

	let user_token = services
		.users
		.find_from_access_token(token)
		.map_ok(Token::User);

	let appservice_token = services
		.appservice
		.find_from_access_token(token)
		.map_ok(Box::new)
		.map_ok(Token::Appservice);

	pin_mut!(user_token, appservice_token);
	match select_ok([user_token.left_future(), appservice_token.right_future()]).await {
		| Err(e) if !e.is_not_found() => Err(e),
		| Ok((token, _)) => Ok(token),
		| _ => Ok(Token::Invalid),
	}
}
