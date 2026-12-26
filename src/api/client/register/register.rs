use std::{any::TypeId, fmt::Write, net::IpAddr};

use axum::extract::State;
use ruma::{
	DeviceId, OwnedUserId, UserId,
	api::client::{
		account::register::{self, LoginType, RegistrationKind, v3::Request as RegisterRequest},
		uiaa::{AuthFlow, AuthType, UiaaInfo},
	},
	thirdparty::Medium,
};
use serde_json::{json, value::to_raw_value};
use tuwunel_core::{Err, Error, Result, debug_info, debug_warn, info, utils, warn};
use tuwunel_service::{
	threepid::Association,
	users::{NewDevice, Register, device::generate_refresh_token},
};

use super::{SESSION_ID_LENGTH, is_matrix_appservice_irc};
use crate::{
	ClientIp, Ruma,
	utils::{Closed, bind_new_account_email, check_email_domain, check_registration_open},
};

const RANDOM_USER_ID_LENGTH: usize = 10;

/// # `POST /_matrix/client/v3/register`
///
/// Register an account on this homeserver.
///
/// You can use [`GET
/// /_matrix/client/v3/register/available`](fn.get_register_available_route.
/// html) to check if the user id is valid and available.
///
/// - Only works if registration is enabled
/// - If type is guest: ignores all parameters except
///   initial_device_display_name
/// - If sender is not appservice: Requires UIAA (but we only use a dummy stage)
/// - If type is not guest and no username is given: Always fails after UIAA
///   check
/// - Creates a new account and populates it with default account data
/// - If `inhibit_login` is false: Creates a device and returns device id and
///   access_token
#[expect(clippy::doc_markdown)]
#[tracing::instrument(skip_all, fields(%client), name = "register")]
pub(crate) async fn register_route(
	State(services): State<crate::State>,
	ClientIp(client): ClientIp,
	body: Ruma<register::v3::Request>,
) -> Result<register::v3::Response> {
	let is_guest = body.kind == RegistrationKind::Guest;
	let emergency_mode_enabled = services
		.config
		.authentication
		.emergency_password
		.is_some();

	gate_registration_allowed(services, &body, is_guest)?;

	// MSC4190: an appservice managing its own devices must register with
	// inhibit_login set; it cannot mint a login session via /register.
	if !body.inhibit_login
		&& body
			.appservice_info
			.as_ref()
			.is_some_and(|appservice| appservice.registration.device_management)
	{
		return Err!(Request(AppserviceLoginUnsupported(
			"Appservice has MSC4190 device management enabled; inhibit_login must be true."
		)));
	}

	let user_id =
		resolve_registration_user_id(services, &body, is_guest, emergency_mode_enabled).await?;

	check_appservice_namespace(services, &body, &user_id, is_guest, emergency_mode_enabled)
		.await?;

	let device_id = body
		.device_id
		.as_deref()
		.filter(|_| !is_guest && !body.inhibit_login);

	// Checked before anything is stored, so a refused ID leaves the name free.
	services
		.users
		.check_device_id(&user_id, device_id)
		.await?;

	let password = body.password.as_deref().filter(|_| !is_guest);

	// On every request, since a later one may replace the password a session kept.
	if let Some(password) = password.filter(|_| body.appservice_info.is_none()) {
		services.users.check_chosen_password(password)?;
	}

	let email_association = enforce_uiaa(services, &body, is_guest).await?;

	if let Some(ref association) = email_association {
		check_email_domain(&services, &association.address)?;
	}

	services
		.users
		.full_register(Register {
			user_id: Some(&user_id),
			password,
			is_appservice: body.appservice_info.is_some(),
			is_guest,
			grant_first_user_admin: true,
			..Default::default()
		})
		.await?;

	bind_registration_email(services, &user_id, email_association.as_ref()).await;

	record_accepted_terms(services, &user_id, &body, is_guest).await?;

	if (!is_guest && body.inhibit_login)
		|| body
			.appservice_info
			.as_ref()
			.is_some_and(|appservice| appservice.registration.device_management)
	{
		return Ok(register::v3::Response {
			user_id,
			device_id: None,
			access_token: None,
			refresh_token: None,
			expires_in: None,
		});
	}

	// Generate new token for the device
	let (access_token, expires_in) = services
		.users
		.generate_access_token(body.refresh_token && !is_guest);

	// Generate a new refresh_token if requested by client
	let refresh_token = expires_in.is_some().then(generate_refresh_token);

	// Create device for this account
	let new_device = NewDevice {
		device_id,
		access_token: Some(&access_token),
		expires_in,
		refresh_token: refresh_token.as_deref(),
		initial_device_display_name: body.initial_device_display_name.as_deref(),
		client_ip: Some(client),
		oauth_idp: None,
	};

	let device_id = services
		.users
		.create_device(&user_id, new_device)
		.await?;

	debug_info!(%user_id, %device_id, "User account was created");

	if body.appservice_info.is_none()
		&& (!is_guest || services.config.admin.room.log_guest_registrations)
	{
		announce_new_user(services, &user_id, &body, is_guest, &client).await?;
	}

	Ok(register::v3::Response {
		user_id,
		device_id: Some(device_id),
		access_token: Some(access_token),
		refresh_token,
		expires_in,
	})
}

fn gate_registration_allowed(
	services: crate::State,
	body: &Ruma<register::v3::Request>,
	is_guest: bool,
) -> Result {
	let user = body.username.as_deref().unwrap_or("");
	let device_name = body
		.initial_device_display_name
		.as_deref()
		.unwrap_or("");

	match check_registration_open(&services, body.appservice_info.as_ref()) {
		| Ok(()) => {},
		| Err(Closed::Password) if is_guest => {},
		| Err(closed @ Closed::Registration) => {
			info!(
				%is_guest,
				%user,
				%device_name,
				"Rejecting registration attempt as registration is disabled"
			);

			return Err(closed.into());
		},
		| Err(closed @ Closed::Password) => {
			debug_warn!(
				%user,
				%device_name,
				"Rejecting registration attempt as password login is disabled"
			);

			return Err(closed.into());
		},
	}

	if is_guest && !services.config.registration.guests.enable {
		debug_warn!(
			%device_name,
			"Guest registration disabled, rejecting guest registration attempt"
		);

		return Err!(Request(GuestAccessForbidden("Guest registration is disabled.")));
	}

	Ok(())
}

async fn resolve_registration_user_id(
	services: crate::State,
	body: &Ruma<register::v3::Request>,
	is_guest: bool,
	emergency_mode_enabled: bool,
) -> Result<OwnedUserId> {
	let (Some(username), false) = (body.username.as_ref(), is_guest) else {
		loop {
			let proposed_user_id = UserId::parse_with_server_name(
				utils::random_string(RANDOM_USER_ID_LENGTH).to_lowercase(),
				services.globals.server_name(),
			)?;

			if !services.users.exists(&proposed_user_id).await {
				return Ok(proposed_user_id);
			}
		}
	};

	let is_irc = is_matrix_appservice_irc(body.appservice_info.as_ref());

	// don't force the username lowercase if it's from matrix-appservice-irc
	let body_username = if is_irc {
		username.clone()
	} else {
		username.to_lowercase()
	};

	let proposed_user_id =
		match UserId::parse_with_server_name(&body_username, services.globals.server_name()) {
			| Ok(user_id) => {
				if let Err(e) = user_id.validate_strict() {
					// unless the username is from the broken matrix appservice IRC bridge, or
					// we are in emergency mode, we should follow synapse's behaviour on
					// not allowing things like spaces and UTF-8 characters in usernames
					if !is_irc && !emergency_mode_enabled {
						return Err!(Request(InvalidUsername(debug_warn!(
							"Username {body_username} contains disallowed characters or spaces: \
							 {e}"
						))));
					}
				}

				user_id
			},
			| Err(e) => {
				return Err!(Request(InvalidUsername(debug_warn!(
					"Username {body_username} is not valid: {e}"
				))));
			},
		};

	services.users.require_local(&proposed_user_id)?;

	if services
		.config
		.registration
		.forbidden_usernames
		.is_match(proposed_user_id.localpart())
		&& !emergency_mode_enabled
	{
		return Err!(Request(InvalidUsername("Username is forbidden")));
	}

	if services.users.exists(&proposed_user_id).await {
		return Err!(Request(UserInUse("User ID is not available.")));
	}

	services
		.users
		.check_creation(&proposed_user_id)
		.await?;

	Ok(proposed_user_id)
}

/// Refuses a name that belongs to an appservice other than the caller.
///
/// A guest's login type is ignored, as everything it sends but a display name
/// for its device is.
async fn check_appservice_namespace(
	services: crate::State,
	body: &Ruma<register::v3::Request>,
	user_id: &UserId,
	is_guest: bool,
	emergency_mode_enabled: bool,
) -> Result {
	if !is_guest && body.body.login_type == Some(LoginType::ApplicationService) {
		match body.appservice_info {
			| Some(ref info) =>
				if !info.is_user_match(user_id) && !emergency_mode_enabled {
					return Err!(Request(Exclusive(
						"Username is not in an appservice namespace."
					)));
				},
			| _ => {
				return Err!(Request(MissingToken("Missing appservice token.")));
			},
		}
	} else if services
		.appservice
		.is_exclusive_user_id(user_id)
		.await
		&& !emergency_mode_enabled
	{
		return Err!(Request(Exclusive("Username is reserved by an appservice.")));
	}

	Ok(())
}

async fn enforce_uiaa(
	services: crate::State,
	body: &Ruma<register::v3::Request>,
	is_guest: bool,
) -> Result<Option<Association>> {
	if body.appservice_info.is_some() || is_guest {
		return Ok(None);
	}

	let token_required = services.registration_tokens.is_enabled().await;
	let terms = services.config.login_terms_params();

	let email_required = services
		.config
		.registration_requires_email(token_required);

	let stages: Vec<AuthType> = [
		token_required.then_some(AuthType::RegistrationToken),
		email_required.then_some(AuthType::EmailIdentity),
		terms.is_some().then_some(AuthType::Terms),
	]
	.into_iter()
	.flatten()
	.collect();

	// A dummy stage still forces the client through UIA when nothing else does.
	let stages = if stages.is_empty() {
		vec![AuthType::Dummy]
	} else {
		stages
	};

	let params = terms
		.as_ref()
		.map(|terms| to_raw_value(&json!({ "m.login.terms": terms })))
		.transpose()?;

	let mut uiaainfo = UiaaInfo {
		flows: vec![AuthFlow { stages }],
		completed: Vec::new(),
		params,
		session: None,
		auth_error: None,
	};

	let server_user = UserId::parse_with_server_name("", services.globals.server_name())?;
	let server_device: &DeviceId = "".into();

	match &body.auth {
		| Some(auth) => {
			let (worked, uiaainfo) = match email_required {
				| true =>
					services
						.uiaa
						.try_auth_registration(
							&server_user,
							server_device,
							auth,
							&uiaainfo,
							body.rate_limit_ip.ok(),
						)
						.await?,
				| false =>
					services
						.uiaa
						.try_auth(
							&server_user,
							server_device,
							auth,
							&uiaainfo,
							body.rate_limit_ip.ok(),
						)
						.await?,
			};

			if !worked {
				return Err(Error::Uiaa(uiaainfo));
			}

			let session = uiaainfo.session.expect("session is always set");
			let claim = (server_user, server_device.to_owned(), session.into());

			let association = match email_required {
				| false => None,
				| true => {
					let association = match services.threepid.redeem_claim(&claim).await {
						| Ok(association) => association,
						| Err(error)
							if error.is_not_found() || matches!(&error, Error::Request(..)) =>
						{
							return Err!(Request(Forbidden("Invalid email identity proof.")));
						},
						| Err(error) => return Err(error),
					};

					if association.medium != Medium::Email {
						return Err!(Request(Forbidden("Invalid email identity proof.")));
					}

					Some(association)
				},
			};

			services
				.uiaa
				.update_uiaa_session(&claim.0, &claim.1, &claim.2, None);

			Ok(association)
		},
		| _ => match body.json_body {
			| None => Err!(Request(NotJson("JSON body is not valid"))),
			| Some(ref json) => {
				uiaainfo.session = Some(utils::random_string(SESSION_ID_LENGTH));
				services.uiaa.create(
					&server_user,
					server_device,
					&uiaainfo,
					json,
					TypeId::of::<RegisterRequest>(),
				);

				Err(Error::Uiaa(uiaainfo))
			},
		},
	}
}

async fn record_accepted_terms(
	services: crate::State,
	user_id: &UserId,
	body: &Ruma<register::v3::Request>,
	is_guest: bool,
) -> Result {
	if is_guest || body.appservice_info.is_some() {
		return Ok(());
	}

	let accepted: Vec<String> = services
		.config
		.registration_terms
		.values()
		.flat_map(|policy| policy.translations.values())
		.map(|translation| translation.url.to_string())
		.collect();

	if accepted.is_empty() {
		return Ok(());
	}

	let event_type = "m.accepted_terms";
	let event = json!({
		"type": event_type,
		"content": { "accepted": accepted },
	});

	services
		.account_data
		.update(None, user_id, event_type.into(), &event)
		.await
}

/// Bind the association spent before account creation.
///
/// Binding remains best effort after `full_register`; ownership of the proof
/// cannot be replayed even when the binding write fails.
async fn bind_registration_email(
	services: crate::State,
	user_id: &UserId,
	association: Option<&Association>,
) {
	if !services.sendmail.is_enabled() {
		return;
	}

	let Some(association) = association else {
		return;
	};

	let validated_at = Some(association.validated_at);

	if let Err(error) =
		bind_new_account_email(&services, user_id, &association.address, validated_at).await
	{
		warn!(%user_id, %error, "Skipping registration email binding");
	}
}

async fn announce_new_user(
	services: crate::State,
	user_id: &UserId,
	body: &Ruma<register::v3::Request>,
	is_guest: bool,
	client: &IpAddr,
) -> Result {
	let mut notice = String::from(if is_guest { "New guest user" } else { "New user" });

	write!(notice, " \"{user_id}\" registered on this server from IP {client}")?;

	if let Some(device_name) = body.initial_device_display_name.as_deref() {
		write!(notice, " with device name {device_name}")?;
	}

	if is_guest {
		debug_info!("{notice}");
	} else {
		info!("{notice}");
	}

	services.admin.notify(&notice).await;

	Ok(())
}
