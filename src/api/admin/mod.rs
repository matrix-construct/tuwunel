// Headroom outside CI's Cargo builds, which keep rustc's default as the alarm.
#![cfg_attr(not(tuwunel_strict_depth), recursion_limit = "256")]

mod get_nonce;
mod is_user_locked;
mod is_user_suspended;
mod lock_user;
mod register;
mod suspend_user;

pub(crate) mod devices;
pub(crate) mod federation;
pub(crate) mod media;
pub(crate) mod misc;
pub(crate) mod rooms;
/// Provides the administrator route builder.
///
/// It groups administrator endpoints for the configured authentication mode.
pub mod routes;
pub(crate) mod tokens;
pub(crate) mod users;

use futures::future::join3;
use log as _;
use ruma::UserId;
pub(crate) use tuwunel_api::router::require_admin;
use tuwunel_api::router::{ClientIp, Ruma, RumaAdmin, RumaResponse, State};
use tuwunel_core::{Config, Err, Result};

pub(crate) use self::{
	get_nonce::admin_register_nonce_route, is_user_locked::is_user_locked_route,
	is_user_suspended::is_user_suspended_route, lock_user::lock_user_route,
	register::admin_register_route, suspend_user::suspend_user_route,
};

/// MSC4323: authorization is checked before account lookups
/// (anti-enumeration) per spec.
async fn authorize(services: &State, caller: &UserId, target: &UserId) -> Result {
	if caller == target {
		return Err!(Request(Forbidden("You cannot suspend or lock your own account")));
	}

	if !services.globals.user_is_local(target) {
		return Err!(Request(InvalidParam("User is not local to this server")));
	}

	let (caller_admin, target_active, target_admin) = join3(
		services.admin.user_is_admin(caller),
		services.users.is_active(target),
		services.admin.user_is_admin(target),
	)
	.await;

	if !caller_admin {
		return Err!(Request(Forbidden("Only server administrators can use this endpoint")));
	}

	if !target_active {
		return Err!(Request(NotFound("Unknown user")));
	}

	if target_admin {
		return Err!(Request(Forbidden(
			"You cannot suspend or lock another server administrator"
		)));
	}

	Ok(())
}

/// Refuses the server user as the target of a user endpoint.
///
/// Its password comes only from the `authentication.emergency_password` option,
/// whose removal
/// signs it out again; a password, session or status set here would outlast
/// that.
pub(crate) fn refuse_server_user(services: State, user_id: &UserId) -> Result {
	if user_id == services.globals.server_user {
		return Err!(Request(InvalidParam(
			"The server user cannot be changed through this endpoint."
		)));
	}

	Ok(())
}

/// True when Matrix Authentication Service delegation is active, in which case
/// the Synapse-mirrored admin routes MAS owns (user admin, login-as,
/// reset_password, registration tokens) are left unregistered and answer 404,
/// mirroring Synapse's de-registration of those servlets.
pub(crate) fn mas_active(config: &Config) -> bool {
	config
		.authentication
		.mas_secret
		.as_deref()
		.is_some_and(|secret| !secret.is_empty())
}

tuwunel_core::mod_ctor! {}
tuwunel_core::mod_dtor! {}
