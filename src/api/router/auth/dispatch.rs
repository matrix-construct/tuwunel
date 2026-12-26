use std::any::TypeId;

use ruma::{
	CanonicalJsonValue,
	api::{
		auth_scheme::{
			AccessToken, AccessTokenOptional, AppserviceToken, AppserviceTokenOptional,
			AuthScheme, NoAccessToken, NoAuthentication,
		},
		client::{
			account::{
				change_password::{self, v3::Request as ChangePasswordRequest},
				deactivate::v3::Request as DeactivateRequest,
			},
			delayed_events::update_delayed_event,
			directory::get_public_rooms::v3::Request as PublicRoomsRequest,
			profile::{
				get_profile::v3::Request as GetProfileRequest,
				get_profile_field::v3::Request as GetProfileFieldRequest,
			},
			session::login::v3::Request as LoginRequest,
		},
		federation::authentication::ServerSignatures,
	},
};
use tuwunel_core::{Err, Error, Result, is_equal_to};
use tuwunel_service::Services;

use super::{Auth, Request, Token, appservice::auth_appservice, server::auth_server};

/// Tag identifying an [`AuthScheme`] for tuwunel's purposes.
///
/// Ruma's `AuthScheme` is a trait, so endpoint-specific bypasses cannot be
/// expressed as enum match arms anymore. This tag is the value-side handle
/// that tells how a request's body is read before it is authenticated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::router) enum Scheme {
	None,
	AccessToken,
	AccessTokenOptional,
	AppserviceToken,
	AppserviceTokenOptional,
	ServerSignatures,
}

/// Trait routing a concrete [`AuthScheme`] through the per-scheme dispatch.
///
/// `dispatch` is intentionally non-generic over the request type; the
/// caller passes `TypeId::of::<T>()` so each impl emits a single body
/// rather than monomorphizing per request.
pub(in crate::router) trait AuthDispatch: AuthScheme {
	const SCHEME: Scheme;

	fn dispatch(
		services: &Services,
		request: &mut Request,
		json_body: Option<&CanonicalJsonValue>,
		token: Token,
		route: TypeId,
	) -> impl Future<Output = Result<Auth>> + Send;
}

impl AuthDispatch for NoAccessToken {
	const SCHEME: Scheme = Scheme::None;

	async fn dispatch(
		services: &Services,
		request: &mut Request,
		json_body: Option<&CanonicalJsonValue>,
		token: Token,
		route: TypeId,
	) -> Result<Auth> {
		<NoAuthentication as AuthDispatch>::dispatch(services, request, json_body, token, route)
			.await
	}
}

impl AuthDispatch for NoAuthentication {
	const SCHEME: Scheme = Scheme::None;

	async fn dispatch(
		services: &Services,
		_request: &mut Request,
		_json_body: Option<&CanonicalJsonValue>,
		token: Token,
		route: TypeId,
	) -> Result<Auth> {
		match token {
			| Token::User(user) => Ok(Auth {
				sender_user: Some(user.0),
				sender_device: Some(user.1),
				_expires_at: user.2,
				..Auth::default()
			}),

			| Token::Appservice(info) => Ok(Auth {
				appservice_info: Some(*info),
				..Auth::default()
			}),

			// Where no setting asks for a token, a stale or unknown one serves anonymously.
			| _ if !asks_for_access_token(services, route) => Ok(Auth::default()),
			| Token::Invalid => unknown_token(),
			| Token::Expired => expired_token(),
			| Token::None => Err!(Request(MissingToken("Missing access token."))),
		}
	}
}

/// Whether a setting asks for an access token on a route that needs none by
/// the specification.
///
/// Ruma declares such a route without authentication, so only the running
/// configuration can tell.
fn asks_for_access_token(services: &Services, route: TypeId) -> bool {
	let config = &services.server.config;
	let is_profile = route == TypeId::of::<GetProfileRequest>()
		|| route == TypeId::of::<GetProfileFieldRequest>();

	let is_public_rooms = route == TypeId::of::<PublicRoomsRequest>();

	(is_profile && config.profile.require_auth)
		|| (is_public_rooms && !config.directory.rooms.allow_without_auth)
}

impl AuthDispatch for AccessToken {
	const SCHEME: Scheme = Scheme::AccessToken;

	async fn dispatch(
		services: &Services,
		request: &mut Request,
		_json_body: Option<&CanonicalJsonValue>,
		token: Token,
		route: TypeId,
	) -> Result<Auth> {
		match token {
			| Token::Invalid => unknown_token(),
			| Token::Expired => expired_token(),
			| Token::Appservice(info) => auth_appservice(services, request, info).await,
			| Token::User(user) => Ok(Auth {
				sender_user: Some(user.0),
				sender_device: Some(user.1),
				_expires_at: user.2,
				..Auth::default()
			}),
			| Token::None if allows_missing_access_token(route) => Ok(Auth::default()),

			| Token::None => Err!(Request(MissingToken("Missing access token."))),
		}
	}
}

/// Allow endpoints with a dedicated unauthenticated authorization path through
/// the request authentication gate.
///
/// Password reset derives its target from a validated and bound email proof in
/// the route. A delayed event action names its event by an unguessable
/// `delay_id`, and the route refuses a missing token on its stable path.
fn allows_missing_access_token(route: TypeId) -> bool {
	route == TypeId::of::<change_password::v3::Request>()
		|| route == TypeId::of::<update_delayed_event::v1::Request>()
}

impl AuthDispatch for AccessTokenOptional {
	const SCHEME: Scheme = Scheme::AccessTokenOptional;

	async fn dispatch(
		services: &Services,
		request: &mut Request,
		_json_body: Option<&CanonicalJsonValue>,
		token: Token,
		route: TypeId,
	) -> Result<Auth> {
		match token {
			| Token::Invalid => unknown_token(),
			| Token::Expired => expired_token(),
			| Token::User(user) => Ok(Auth {
				sender_user: Some(user.0),
				sender_device: Some(user.1),
				_expires_at: user.2,
				..Auth::default()
			}),
			| Token::Appservice(info) if is_account_management(route) => Ok(Auth {
				appservice_info: Some(*info),
				..Auth::default()
			}),
			| Token::Appservice(info) => auth_appservice(services, request, info).await,
			| Token::None => Ok(Auth::default()),
		}
	}
}

/// Whether the route manages an account, which an appservice may not do as its
/// user.
///
/// The request keeps its registration and names no user, so the route refuses
/// it as one without a token.
fn is_account_management(route: TypeId) -> bool {
	route == TypeId::of::<ChangePasswordRequest>() || route == TypeId::of::<DeactivateRequest>()
}

impl AuthDispatch for AppserviceToken {
	const SCHEME: Scheme = Scheme::AppserviceToken;

	async fn dispatch(
		_services: &Services,
		_request: &mut Request,
		_json_body: Option<&CanonicalJsonValue>,
		token: Token,
		_route: TypeId,
	) -> Result<Auth> {
		match token {
			| Token::Invalid => unknown_token(),
			| Token::Expired => expired_token(),
			| Token::User(_) =>
				Err!(Request(Forbidden("Appservice tokens must be used on this endpoint."))),
			| Token::Appservice(info) => Ok(Auth {
				appservice_info: Some(*info),
				..Auth::default()
			}),
			| Token::None => Err!(Request(MissingToken("Missing access token."))),
		}
	}
}

impl AuthDispatch for AppserviceTokenOptional {
	const SCHEME: Scheme = Scheme::AppserviceTokenOptional;

	async fn dispatch(
		_services: &Services,
		_request: &mut Request,
		json_body: Option<&CanonicalJsonValue>,
		token: Token,
		route: TypeId,
	) -> Result<Auth> {
		let is_login = route == TypeId::of::<LoginRequest>();

		match token {
			| Token::Appservice(info) => Ok(Auth {
				appservice_info: Some(*info),
				..Auth::default()
			}),
			| _ if is_login && !is_appservice_login(json_body) => Ok(Auth::default()),
			| Token::Invalid => unknown_token(),
			| Token::Expired => expired_token(),
			| Token::User(_) if is_login => unknown_token(),
			| Token::User(user) => Ok(Auth {
				sender_user: Some(user.0),
				sender_device: Some(user.1),
				_expires_at: user.2,
				..Auth::default()
			}),
			| Token::None => Ok(Auth::default()),
		}
	}
}

/// Whether a login is an appservice's own, the one kind that reads the request's
/// token.
///
/// A client that signs a user in again may still send the token of the ended
/// session, which must not stop it.
fn is_appservice_login(json_body: Option<&CanonicalJsonValue>) -> bool {
	json_body
		.and_then(CanonicalJsonValue::as_object)
		.and_then(|body| body.get("type"))
		.and_then(CanonicalJsonValue::as_str)
		.is_some_and(is_equal_to!("m.login.application_service"))
}

impl AuthDispatch for ServerSignatures {
	const SCHEME: Scheme = Scheme::ServerSignatures;

	async fn dispatch(
		services: &Services,
		request: &mut Request,
		json_body: Option<&CanonicalJsonValue>,
		token: Token,
		_route: TypeId,
	) -> Result<Auth> {
		match token {
			| Token::Invalid => unknown_token(),
			| Token::Expired => expired_token(),
			| Token::Appservice(_) | Token::User(_) =>
				Err!(Request(Unauthorized("Server signatures must be used on this endpoint."))),
			| Token::None => Ok(auth_server(services, request, json_body).await?),
		}
	}
}

fn unknown_token() -> Result<Auth> {
	let soft_logout = false;

	Err(Error::unknown_token(soft_logout, "Unknown access token."))
}

// Kept until a later device token expires, so a retry or concurrent request reads as expired.
fn expired_token() -> Result<Auth> {
	let soft_logout = true;

	Err(Error::unknown_token(soft_logout, "Expired access token."))
}

#[cfg(test)]
mod tests {
	use ruma::api::client::{
		delayed_events::update_delayed_event::msc4140_v1::Request as UpdateByBodyRequest,
		discovery::get_supported_versions, rtc::transports,
	};

	use super::*;

	#[test]
	fn dedicated_routes_bypass_access_token_auth() {
		assert!(allows_missing_access_token(TypeId::of::<change_password::v3::Request>()));
		assert!(allows_missing_access_token(TypeId::of::<update_delayed_event::v1::Request>()));
		assert!(!allows_missing_access_token(TypeId::of::<get_supported_versions::Request>()));
		assert!(!allows_missing_access_token(TypeId::of::<UpdateByBodyRequest>()));
	}

	#[test]
	fn rtc_transports_require_an_access_token() {
		assert!(!allows_missing_access_token(TypeId::of::<transports::v1::Request>()));
		assert!(!allows_missing_access_token(TypeId::of::<transports::msc4143::Request>()));
	}
}
