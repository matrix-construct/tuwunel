//! The accounts whose password change is tried, one of each kind.
//!
//! They differ in where the password is kept, in whether there is one, and in
//! how the account can confirm itself.

use reqwest::StatusCode;
use tuwunel_core::{
	Result,
	ruma::{OwnedUserId, UserId},
};
use tuwunel_service::{
	Services,
	users::{NewDevice, PASSWORD_SENTINEL},
};

use super::client::{PASSWORD, register};

/// An account, and what its request to change the password meets.
///
/// In order: the localpart, the password, the origin, the one stage it can
/// confirm itself with while JWT sign-in is off, and the refusal of a request
/// that was confirmed.
type Account = (
	&'static str,
	Option<&'static str>,
	&'static str,
	Option<&'static str>,
	Option<(StatusCode, &'static str)>,
);

const KNOWN: Option<&str> = Some(PASSWORD);
const UNKNOWN: Option<&str> = Some(PASSWORD_SENTINEL);
const BY_PASSWORD: Option<&str> = Some("m.login.password");
const BY_SSO: Option<&str> = Some("m.login.sso");
const ELSEWHERE: Option<(StatusCode, &str)> = Some((StatusCode::BAD_REQUEST, "M_INVALID_PARAM"));
const DEACTIVATED: Option<(StatusCode, &str)> =
	Some((StatusCode::FORBIDDEN, "M_USER_DEACTIVATED"));

pub(super) const ACCOUNTS: [Account; 9] = [
	("local", KNOWN, "password", BY_PASSWORD, None),
	("suspended", KNOWN, "password", BY_PASSWORD, None),
	("unrecorded", KNOWN, "password", BY_PASSWORD, None),
	("reactivated", None, "password", None, None),
	("sso", UNKNOWN, "sso", BY_SSO, None),
	("ldap", UNKNOWN, "ldap", None, ELSEWHERE),
	("jwt", UNKNOWN, "jwt", None, ELSEWHERE),
	("oidc", UNKNOWN, "oidc", None, ELSEWHERE),
	("guest", None, "password", None, DEACTIVATED),
];

/// Creates every account, each with a device holding its token.
///
/// Three then get what creation cannot give them: a suspension, a return from
/// deactivation without a password, and the loss of the recorded origin.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn create_all(services: &Services) -> Result {
	let users = &services.users;

	for (name, password, origin, ..) in ACCOUNTS {
		let token = token(name);

		if password == KNOWN {
			register(services, name, &token).await?;
			continue;
		}

		let user_id = user_id(services, name)?;
		let device = NewDevice {
			access_token: Some(&token),
			..Default::default()
		};

		users
			.create(&user_id, password, Some(origin))
			.await?;

		users.create_device(&user_id, device).await?;
	}

	let suspended = user_id(services, "suspended")?;

	users.set_suspended(&suspended, &suspended);
	users
		.reactivate_account(&user_id(services, "reactivated")?)
		.await?;

	services.db["userid_origin"].remove(&user_id(services, "unrecorded")?);

	Ok(())
}

pub(super) fn user_id(services: &Services, name: &str) -> Result<OwnedUserId> {
	Ok(UserId::parse_with_server_name(name, services.globals.server_name())?)
}

pub(super) fn token(name: &str) -> String {
	format!("change-password-capability-access-token-{name}")
}
