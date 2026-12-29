use axum::extract::State;
use ruma::{
	OwnedUserId,
	api::client::{
		account::change_password,
		uiaa::{AuthData, AuthFlow, AuthType, EmailIdentity, ThirdpartyIdCredentials, UiaaInfo},
	},
	thirdparty::Medium,
};
use serde_json::{json, value::to_raw_value};
use tuwunel_core::{Err, Error, Result, err, info, utils::OptionExt};

use crate::{ClientIp, Ruma, router::auth_uiaa};

/// # `POST /_matrix/client/r0/account/password`
///
/// Changes the password of this account.
///
/// - Authenticated changes require UIAA to verify the current user
/// - Logged-out resets consume a validated email proof and derive the target
///   from its reverse binding; without one, the answer names it as the way to
///   authenticate
/// - Changes the password of the authenticated or proof-bound user
/// - Refused while password login is off, since the new password could not sign
///   in
/// - Refuses a new password that is too short before it asks for the old one or
///   spends a proof
/// - The password hash is calculated using argon2 with 32 character salt, the
///   plain password is
/// not saved
///
/// If `logout_devices` is true, authenticated changes apply the following
/// actions to each device except the sender device. Logged-out resets apply
/// them to every device:
/// - Invalidates access token
/// - Deletes device metadata (device id, device display name, last seen ip,
///   last seen ts)
/// - Forgets to-device events
/// - Triggers device list updates
#[tracing::instrument(skip_all, fields(%client), name = "change_password")]
pub(crate) async fn change_password_route(
	State(services): State<crate::State>,
	ClientIp(client): ClientIp,
	body: Ruma<change_password::v3::Request>,
) -> Result<change_password::v3::Response> {
	// Ahead of the match, which spends an emailed proof.
	if !services.config.authentication.login.with_password {
		return Err!(Request(Forbidden("Password login is disabled on this server.")));
	}

	let sender_user = match (body.sender_user.as_ref(), body.auth.as_ref()) {
		| (None, Some(AuthData::EmailIdentity(EmailIdentity { thirdparty_id_creds, .. }))) => {
			services
				.users
				.check_chosen_password(&body.new_password)?;

			redeem_password_reset(services, thirdparty_id_creds).await?
		},
		// With no mail relay there is no proof to ask for.
		| (None, _) if !services.sendmail.is_enabled() => return Err(missing_token()),
		| (None, auth) =>
			return Err(ask_for_email_proof(auth.map(|_| missing_token()).as_ref())),
		| (Some(_), _) => {
			services
				.users
				.check_chosen_password(&body.new_password)?;

			auth_uiaa(&services, &body).await?
		},
	};

	services
		.users
		.set_password_if_active(&sender_user, Some(&body.new_password))
		.await?;

	if body.logout_devices {
		// A logged-out reset has no current device to preserve.
		services
			.users
			.remove_devices(&sender_user, body.sender_device.as_deref())
			.await;
	}

	info!("User {sender_user} changed their password.");

	services
		.admin
		.notify(&format!("User {sender_user} changed their password."))
		.await;

	Ok(change_password::v3::Response {})
}

/// Redeems the email proof of a signed-out reset for the account it is bound
/// to.
///
/// Every way a proof can fail gets one answer, so it tells a stranger nothing
/// about the address or the account. A deactivated or locked account is told
/// so, since the proof held.
#[tracing::instrument(level = "debug", skip_all)]
async fn redeem_password_reset(
	services: crate::State,
	creds: &ThirdpartyIdCredentials,
) -> Result<OwnedUserId> {
	let association = match services
		.threepid
		.redeem_validated(creds.sid.as_str(), creds.client_secret.as_str())
		.await
	{
		| Ok(association) => Some(association),
		| Err(error) if error.is_not_found() || matches!(&error, Error::Request(..)) => None,
		| Err(error) => return Err(error),
	};

	let user_id = association
		.filter(|association| association.medium == Medium::Email)
		.map_async(async |association| {
			services
				.threepid
				.user_id_for_email(&association.address)
				.await
		})
		.await
		.transpose()?
		.flatten()
		.ok_or_else(|| {
			// Clients wait for this code while the link in the mail is unopened.
			let refused = err!(Request(Unauthorized("Invalid email identity proof.")));

			ask_for_email_proof(Some(&refused))
		})?;

	// Deactivation keeps the email binding, and setting a password would
	// reactivate the account.
	services.users.deactivated_check(&user_id).await?;

	// A locked account may only log out, and a reset would end its sessions.
	services.users.locked_check(&user_id).await?;

	Ok(user_id)
}

fn missing_token() -> Error { err!(Request(MissingToken("Missing access token."))) }

/// Asks a signed-out caller for an email proof, naming what was wrong with the
/// request if anything was.
///
/// It gives no session: the proof travels whole in each request, and a caller
/// nobody knows should not make the server store anything.
fn ask_for_email_proof(refused: Option<&Error>) -> Error {
	Error::Uiaa(UiaaInfo {
		flows: vec![AuthFlow::new(vec![AuthType::EmailIdentity])],
		params: to_raw_value(&json!({})).ok(),
		auth_error: refused.map(Error::client_body).map(Box::new),
		..Default::default()
	})
}
