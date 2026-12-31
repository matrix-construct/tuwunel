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

/// Lets only server administrators change another account's state (MSC4323).
///
/// Administrators may read the state of their own account.
async fn authorize_change(services: &State, caller: &UserId, target: &UserId) -> Result {
	if caller == target {
		return Err!(Request(Forbidden("You cannot suspend or lock your own account")));
	}

	authorize(services, caller, target).await
}

/// Refuses a caller who may not read an account's state (MSC4323).
///
/// The caller is judged before anything is looked up about the account, so the
/// refusal says nothing about it. An account without a password counts as
/// unknown only once it was deactivated.
async fn authorize(services: &State, caller: &UserId, target: &UserId) -> Result {
	if !services.admin.user_is_admin(caller).await {
		return Err!(Request(Forbidden("Only server administrators can use this endpoint")));
	}

	if !services.globals.user_is_local(target) {
		return Err!(Request(InvalidParam("User is not local to this server")));
	}

	if caller == target {
		return Ok(());
	}

	if !services.users.exists(target).await || services.users.was_deactivated(target).await {
		return Err!(Request(NotFound("Unknown user")));
	}

	if services.admin.user_is_admin(target).await {
		return Err!(Request(Forbidden(
			"You cannot suspend or lock another server administrator"
		)));
	}

	Ok(())
}

/// Refuses a target user who belongs to another server or has no account.
///
/// The device endpoints have a check of their own, since Synapse words their
/// errors differently.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn require_local_user(services: State, user_id: &UserId) -> Result {
	if !services.globals.user_is_local(user_id) {
		return Err!(Request(InvalidParam("Can only look up local users")));
	}

	if !services.users.exists(user_id).await {
		return Err!(Request(NotFound("User not found")));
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
