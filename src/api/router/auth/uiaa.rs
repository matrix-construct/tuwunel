use std::{any::TypeId, borrow::Cow};

use ruma::{
	CanonicalJsonValue, DeviceId, OwnedUserId, UserId,
	api::{
		IncomingRequest,
		client::uiaa::{AuthData, AuthFlow, AuthType, UiaaInfo},
	},
};
use serde_json::{json, value::to_raw_value};
use tuwunel_core::{
	Err, Error, Result, err, is_equal_to, utils,
	utils::{
		BoolExt, OptionExt,
		future::{OptionFutureExt, TryExtExt},
	},
};
use tuwunel_service::{Services, oauth::Provider, uiaa::SESSION_ID_LENGTH};

#[cfg(feature = "jwt_login")]
use super::jwt::validate_user;
use crate::Ruma;

/// Authenticates a user through the request's UIAA flow.
///
/// The configured authentication stages determine whether the flow is complete.
pub async fn auth_uiaa<T>(services: &Services, body: &Ruma<T>) -> Result<OwnedUserId>
where
	T: IncomingRequest + Send + Sync + 'static,
{
	let (stages, bound_idp) =
		uiaa_stages(services, body.sender_user.as_deref(), body.sender_device.as_deref()).await;

	let flows = stages
		.map(|stage| AuthFlow::new(vec![stage]))
		.collect();

	let challenge = UiaaInfo {
		flows,
		params: to_raw_value(&json!({})).ok(),
		..Default::default()
	};

	match body
		.json_body
		.as_ref()
		.and_then(CanonicalJsonValue::as_object)
		.and_then(|body| body.get("auth"))
		.cloned()
		.map(CanonicalJsonValue::into)
		.map(serde_json::from_value)
		.transpose()?
	{
		#[cfg(feature = "jwt_login")]
		| Some(AuthData::Jwt(ref jwt)) => {
			let sender_user = validate_user(services, &jwt.token)?;

			if !services.users.exists(&sender_user).await {
				return Err!(Request(NotFound("User {sender_user} is not registered.")));
			}

			services
				.users
				.deactivated_check(&sender_user)
				.await?;

			// Success!
			Ok(sender_user)
		},
		#[cfg(not(feature = "jwt_login"))]
		| Some(AuthData::Jwt(_)) => Err!(Request(Unauthorized("JWT login is not enabled."))),
		| Some(ref auth) => {
			let sender_user = body
				.sender_user
				.as_deref()
				.ok_or_else(|| err!(Request(MissingToken("Missing access token."))))?;

			let sender_device = body.sender_device()?;
			let (worked, challenge) = services
				.uiaa
				.try_auth(sender_user, sender_device, auth, &challenge, body.rate_limit_ip.ok())
				.await?;

			if !worked {
				return Err(Error::Uiaa(challenge));
			}

			// Success!
			Ok(sender_user.to_owned())
		},
		| _ => match body.json_body {
			| Some(ref json) => {
				let sender_user = body
					.sender_user
					.as_deref()
					.ok_or_else(|| err!(Request(MissingToken("Missing access token."))))?;

				let sender_device = body.sender_device()?;
				let challenge = with_session(services, challenge, bound_idp.as_deref());

				services.uiaa.create(
					sender_user,
					sender_device,
					&challenge,
					json,
					TypeId::of::<T>(),
				);

				Err(Error::Uiaa(challenge))
			},
			| _ => Err!(Request(NotJson("JSON body is not valid"))),
		},
	}
}

/// Returns the stages a user can authenticate again with, and the identity
/// provider bound to the SSO one.
///
/// Each stage is a flow of its own. A user without any cannot complete a
/// request that asks for authentication again.
#[tracing::instrument(level = "debug", skip_all)]
pub async fn uiaa_stages<'a>(
	services: &'a Services,
	sender_user: Option<&UserId>,
	sender_device: Option<&DeviceId>,
) -> (impl Iterator<Item = AuthType> + use<>, Option<Cow<'a, str>>) {
	let user_origin = sender_user
		.map_async(|sender_user| services.users.origin(sender_user).ok())
		.unwrap_or(None)
		.await;

	let ldap_origin = cfg!(feature = "ldap")
		&& services.config.ldap.enable
		&& user_origin.as_deref() == Some("ldap");

	let has_password = |sender_user| {
		services
			.users
			.has_password(sender_user)
			.unwrap_or(false)
	};

	let has_password = ldap_origin
		|| sender_user
			.map_async(has_password)
			.unwrap_or(false)
			.await;

	let bound_idp = sender_user
		.map_async(|sender_user| {
			select_idp(services, sender_user, sender_device, user_origin.as_deref())
		})
		.await
		.flatten();

	let has_jwt = cfg!(feature = "jwt_login") && services.config.jwt.enable;
	let stages = [
		(has_password, AuthType::Password),
		(bound_idp.is_some(), AuthType::Sso),
		(has_jwt, AuthType::Jwt),
	]
	.into_iter()
	.filter_map(|(offered, stage)| offered.then_some(stage));

	(stages, bound_idp)
}

/// Choose the identity provider to bind to the UIAA session's SSO stage.
///
/// A device the OIDC token endpoint tagged binds its own provider. Otherwise an
/// `sso` account on a single-provider server binds that provider. Failing both,
/// it binds a configured provider the account's sessions link, as ranked by
/// `Sessions::linked_provider`. The SSO callback completes the stage only for
/// an identity that resolves to the UIAA session's owner.
async fn select_idp<'a>(
	services: &'a Services,
	sender_user: &UserId,
	sender_device: Option<&DeviceId>,
	user_origin: Option<&str>,
) -> Option<Cow<'a, str>> {
	let tagged = sender_device
		.map_async(|device_id| {
			services
				.users
				.get_oidc_device_idp(sender_user, device_id)
		})
		.await
		.flatten()
		.map(Cow::Owned)
		.or_else(|| {
			let single = user_origin.is_some_and(is_equal_to!("sso"))
				&& services.config.identity_provider.len() == 1;

			single
				.and_then(|| services.oauth.providers.find_default_config())
				.map(|provider| Cow::Borrowed(provider.id()))
		});

	tagged
		.is_none()
		.then_async(|| {
			services
				.oauth
				.sessions
				.linked_provider(sender_user)
		})
		.await
		.flatten()
		.map(Cow::Borrowed)
		.or(tagged)
}

/// Gives a challenge the session its stages complete in.
///
/// The SSO fallback page routes re-authentication to the provider bound here.
/// It is named by its published ID, or as bound when none is configured for it.
fn with_session(services: &Services, challenge: UiaaInfo, bound_idp: Option<&str>) -> UiaaInfo {
	let session = Some(utils::random_string(SESSION_ID_LENGTH));
	let Some(idp) = bound_idp else {
		return UiaaInfo { session, ..challenge };
	};

	let idp = services
		.oauth
		.providers
		.find_config(idp)
		.map(Provider::published_id)
		.unwrap_or_else(|_| idp.into());

	let params = to_raw_value(&json!({
		"m.login.sso": {
			"identity_providers": [{"id": idp}]
		}
	}))
	.ok();

	UiaaInfo { session, params, ..challenge }
}
