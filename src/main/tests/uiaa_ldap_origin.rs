#![cfg(test)]
#![cfg(feature = "ldap")]

use tuwunel_core::{
	Err, Result,
	ruma::{
		UserId,
		api::client::uiaa::{AuthData, MatrixUserIdentifier, Password, UiaaInfo, UserIdentifier},
	},
};
use tuwunel_service::Services;

use self::{directory::Directory, maintain::maintain};

#[path = "fixture/directory.rs"]
mod directory;
#[path = "fixture/maintain.rs"]
mod maintain;

/// A password-origin account must not reach LDAP during UIA reauthentication,
/// even with LDAP enabled. Otherwise a wrong password triggers a directory-wide
/// search against the configured server (matrix-construct/tuwunel#255).
#[test]
fn uiaa_password_account_skips_ldap() -> Result {
	let directory = Directory::start()?;
	let uri = directory.uri_option();

	maintain("uiaa-ldap", ["ldap.enable=true", uri.as_str()], reauth)?;

	let hits = directory.connections();

	if hits != 0 {
		return Err!("LDAP was contacted {hits} time(s) for a password-origin account");
	}

	Ok(())
}

async fn reauth(services: &Services) -> Result {
	let user_id = UserId::parse_with_server_name("alice", services.globals.server_name())?;

	services
		.users
		.create(&user_id, Some("correct-horse"), None)
		.await?;

	let auth = AuthData::Password(Password::new(
		UserIdentifier::Matrix(MatrixUserIdentifier::new(user_id.localpart().to_owned())),
		"wrong-password".to_owned(),
	));

	let (worked, _) = services
		.uiaa
		.try_auth(
			&user_id,
			"ALICEDEVICE".into(),
			&auth,
			&UiaaInfo::default(),
			Some([192, 0, 2, 1].into()),
		)
		.await?;

	if worked {
		return Err!("a wrong password must not satisfy UIA");
	}

	Ok(())
}
