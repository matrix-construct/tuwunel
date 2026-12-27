mod appservice;
mod fallback;
#[cfg(feature = "jwt_login")]
pub(crate) mod jwt;
mod ldap;
mod logout;
mod password;
mod refresh;
mod sso;
mod token;
mod uiaa_fallback;

use axum::extract::State;
use ruma::{
	UserId,
	api::client::session::{
		get_login_types::{
			self,
			v3::{
				ApplicationServiceLoginType, IdentityProvider, JwtLoginType, LoginType,
				PasswordLoginType, Response as LoginTypes, SsoLoginType, TokenLoginType,
			},
		},
		login::{
			self,
			v3::{DiscoveryInfo, HomeserverInfo, LoginInfo},
		},
	},
};
use tuwunel_core::{
	Err, Result, err, info,
	utils::{stream::ReadyExt, string::is_namespaced_id},
};
use tuwunel_service::{
	Services,
	antispam::Login,
	users::{LoginToken, NewDevice, device::generate_refresh_token},
};

#[cfg(feature = "jwt_login")]
use self::jwt::handle_login as jwt_handle_login;
use self::{
	appservice::handle_login as appservice_handle_login, ldap::ldap_login,
	password::handle_login as password_handle_login, token::handle_login as token_handle_login,
};
pub(crate) use self::{
	fallback::{login_fallback_js_route, login_fallback_route},
	logout::{logout_all_route, logout_route},
	refresh::refresh_token_route,
	sso::{
		sso_callback_route, sso_complete_js_route, sso_continue_route, sso_css_route,
		sso_login_route, sso_login_with_provider_route,
	},
	token::login_token_route,
	uiaa_fallback::{uiaa_fallback_route, uiaa_fallback_submit_route},
};
use super::TOKEN_LENGTH;
use crate::{ClientIp, Ruma, RumaInline, UserAgent};

/// # `GET /_matrix/client/v3/login`
///
/// Get the supported login types of this server. One of these should be used as
/// the `type` field when logging in.
#[tracing::instrument(skip_all, fields(%client), name = "login")]
pub(crate) async fn get_login_types_route(
	State(services): State<crate::State>,
	ClientIp(client): ClientIp,
	_body: RumaInline<get_login_types::v3::Request>,
) -> Result<LoginTypes> {
	let flows = login_types(&services).collect();

	Ok(LoginTypes { flows })
}

/// The login types this server accepts.
///
/// A single sign-on ends with a token login, so neither is listed while token
/// login is off.
fn login_types(services: &Services) -> impl Iterator<Item = LoginType> + use<> {
	let config = &services.config.authentication.login;
	let get_login_token = config.via_existing_session;

	let list_idps = config.via_token && services.config.lists_identity_providers();

	let identity_providers: Option<Vec<_>> = list_idps.then(|| {
		services
			.config
			.identity_provider
			.values()
			.map(|config| IdentityProvider {
				id: config.published_id().into_owned(),
				brand: is_namespaced_id(&config.brand).then(|| config.brand.as_str().into()),
				icon: config.published_icon().map(ToOwned::to_owned),
				name: config.display_name().to_owned(),
			})
			.collect()
	});

	let show_sso = config.via_token
		&& identity_providers
			.as_ref()
			.is_none_or(|providers| !providers.is_empty());

	let appservice = Some(LoginType::ApplicationService(ApplicationServiceLoginType::default()));

	let token = config
		.via_token
		.then(|| LoginType::Token(TokenLoginType { get_login_token }));

	let password = config
		.with_password
		.then(|| LoginType::Password(PasswordLoginType::default()));

	let sso = show_sso.then(|| {
		LoginType::Sso(SsoLoginType {
			identity_providers: identity_providers.unwrap_or_default(),
			oauth_aware_preferred: config.oidc_aware_preferred,
		})
	});

	let has_jwt = cfg!(feature = "jwt_login") && services.config.jwt.enable;
	let jwt = has_jwt.then(|| LoginType::Jwt(JwtLoginType::default()));

	[appservice, token, password, sso, jwt]
		.into_iter()
		.flatten()
}

/// # `POST /_matrix/client/v3/login`
///
/// Authenticates the user and returns an access token it can use in subsequent
/// requests.
///
/// - The user needs to authenticate using their password (or if enabled using a
///   JSON Web Token)
/// - If `device_id` is known: issues a new access token for that device, whose
///   earlier tokens stop working
/// - If `device_id` is unknown: creates a new device
/// - Returns access token that is associated with the user and device
///
/// Note: You can use [`GET
/// /_matrix/client/r0/login`](fn.get_supported_versions_route.html) to see
/// supported login types.
#[tracing::instrument(
	name = "login",
	level = "debug",
	skip_all,
	fields(client = %client_ip),
)]
pub(crate) async fn login_route(
	State(services): State<crate::State>,
	ClientIp(client_ip): ClientIp,
	user_agent: UserAgent,
	body: Ruma<login::v3::Request>,
) -> Result<login::v3::Response> {
	let LoginToken { user_id, idp_id } = match &body.login_info {
		| LoginInfo::Token(info) => token_handle_login(&services, &body, info).await?,
		#[cfg(feature = "jwt_login")]
		| LoginInfo::Jwt(info) if services.config.jwt.enable =>
			jwt_handle_login(&services, &body, info)
				.await?
				.into(),
		| LoginInfo::ApplicationService(info) => appservice_handle_login(&services, &body, info)
			.await?
			.into(),
		| LoginInfo::Password(info) if services.config.authentication.login.with_password => {
			let client = body
				.rate_limit_ip
				.map_err(|message| err!("{message}"))?;

			password_handle_login(&services, info, client)
				.await?
				.into()
		},
		| _ => {
			return Err!(Request(Unknown(debug_warn!("Invalid or unsupported login type"))));
		},
	};

	require_account_usable(&services, &user_id, &body.login_info).await?;

	let login = Login {
		user_id: &user_id,
		device_id: body.device_id.as_deref(),
		initial_display_name: body.initial_device_display_name.as_deref(),
		user_agent: user_agent.as_str(),
		ip: client_ip,
		auth_provider_id: idp_id.as_deref(),
	};

	let usable = require_account_usable(&services, &user_id, &body.login_info);

	services
		.antispam
		.check_login_for_spam(login, usable)
		.await?;

	let by_jwt = matches!(body.login_info, LoginInfo::Jwt(_));

	// This login makes accounts without the rest of a registration.
	if by_jwt {
		services
			.account_data
			.seed_push_rules(&user_id)
			.await?;
	}

	// Only another JWT extends an expiring session, so the issuer decides how long it lasts.
	let expiring = by_jwt && services.config.jwt.expire_access_token;

	let refreshable = body.body.refresh_token && !expiring;
	let (access_token, expires_in) = services
		.users
		.generate_access_token(expiring || refreshable);

	let refresh_token = refreshable.then(generate_refresh_token);

	let device_id = if let Some(device_id) = &body.device_id
		&& services
			.users
			.all_device_ids(&user_id)
			.ready_any(|existing_device_id| existing_device_id == device_id)
			.await
	{
		services
			.users
			.set_access_token(
				&user_id,
				device_id,
				&access_token,
				expires_in,
				refresh_token.as_deref(),
			)
			.await?;

		device_id.clone()
	} else {
		let new_device = NewDevice {
			device_id: body.device_id.as_deref(),
			access_token: Some(&access_token),
			expires_in,
			refresh_token: refresh_token.as_deref(),
			initial_device_display_name: body.initial_device_display_name.as_deref(),
			client_ip: Some(client_ip),
			oauth_idp: None,
		};

		services
			.users
			.create_device(&user_id, new_device)
			.await?
	};

	info!("{user_id} logged in");

	let home_server = services.server.name.clone().into();

	// Send client well-known information when configured, so the client can reconfigure itself.
	let well_known: Option<DiscoveryInfo> = services
		.config
		.well_known
		.client
		.as_ref()
		.map(ToString::to_string)
		.map(HomeserverInfo::new)
		.map(DiscoveryInfo::new);

	#[expect(deprecated)]
	Ok(login::v3::Response {
		user_id,
		access_token,
		device_id,
		home_server,
		well_known,
		expires_in,
		refresh_token,
	})
}

/// Refuses a login to a deactivated or locked account.
///
/// Appservice users are often passwordless, which reads as deactivated, so an
/// appservice login checks only the lock.
#[tracing::instrument(level = "debug", skip_all)]
async fn require_account_usable(
	services: &Services,
	user_id: &UserId,
	info: &LoginInfo,
) -> Result {
	if !matches!(info, LoginInfo::ApplicationService(_)) {
		services.users.deactivated_check(user_id).await?;
	}

	services.users.locked_check(user_id).await
}
