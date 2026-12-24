#![cfg(test)]
#![cfg(feature = "ldap")]

use tuwunel_core::{
	Err, Result,
	ruma::{
		UserId,
		api::client::uiaa::{
			AuthData, AuthFlow, AuthType, MatrixUserIdentifier, Password, UiaaInfo,
			UserIdentifier,
		},
	},
};
use tuwunel_service::{Services, users::PASSWORD_SENTINEL};

use self::{
	directory::{Directory, PASSWORD as DIRECTORY_PASSWORD},
	maintain::maintain,
};

#[path = "fixture/directory.rs"]
mod directory;
#[path = "fixture/maintain.rs"]
mod maintain;

const PASSWORD: &str = "correct-horse";

/// Only an account that LDAP created confirms its password with the directory.
///
/// A password-origin account must not reach it even when its password is wrong
/// (matrix-construct/tuwunel#255). An LDAP account binds as it does at sign-in,
/// so a `{username}` template needs one connection and no search.
#[test]
fn reaches_ldap_only_for_ldap_accounts() -> Result {
	let directory = Directory::start()?;
	let uri = directory.uri_option();
	let options = [
		"ldap.enable=true",
		uri.as_str(),
		"ldap.bind_dn=\"uid={username},ou=people,dc=example,dc=org\"",
	];

	maintain("uiaa-ldap", options, async |services| reauth(services, &directory).await)
}

async fn reauth(services: &Services, directory: &Directory) -> Result {
	let users = &services.users;
	let server_name = services.globals.server_name();
	let alice = UserId::parse_with_server_name("alice", server_name)?;
	let bob = UserId::parse_with_server_name("bob", server_name)?;

	users.create(&alice, Some(PASSWORD), None).await?;

	users
		.create(&bob, Some(PASSWORD_SENTINEL), Some("ldap"))
		.await?;

	for (user_id, password, confirms, connections) in [
		(&alice, "wrong-password", false, 0),
		(&alice, DIRECTORY_PASSWORD, false, 0),
		(&bob, "wrong-password", false, 1),
		(&bob, DIRECTORY_PASSWORD, true, 1),
	] {
		let before = directory.connections();
		let confirmed = confirms_password(services, user_id, password).await?;
		let made = directory.connections().saturating_sub(before);

		if (confirmed, made) != (confirms, connections) {
			return Err!(
				"{user_id} with {password:?}: confirmed {confirmed} over {made} connection(s)"
			);
		}
	}

	Ok(())
}

async fn confirms_password(
	services: &Services,
	user_id: &UserId,
	password: &str,
) -> Result<bool> {
	let auth = AuthData::Password(Password::new(
		UserIdentifier::Matrix(MatrixUserIdentifier::new(user_id.localpart().to_owned())),
		password.to_owned(),
	));

	let flows = UiaaInfo {
		flows: vec![AuthFlow::new(vec![AuthType::Password])],
		..Default::default()
	};

	let (confirmed, _) = services
		.uiaa
		.try_auth(user_id, "DEVICE".into(), &auth, &flows, Some([192, 0, 2, 1].into()))
		.await?;

	Ok(confirmed)
}
