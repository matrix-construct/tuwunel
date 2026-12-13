#![cfg(test)]

use tuwunel_core::{Err, Result, ruma::UserId};
use tuwunel_service::{
	Services,
	users::{LoginTokenPurpose, Register},
};

use self::maintain::maintain;

#[path = "fixture/maintain.rs"]
mod maintain;

/// The OIDC server (next-gen auth) constructs in native mode with no
/// third-party `identity_provider`, and the login-token tail the native handler
/// relies on round-trips for a freshly registered local account.
#[test]
fn native_oidc_serves_local_accounts() -> Result {
	let options = [
		"well_known.client=\"https://localhost\"",
		"authentication.oidc.native_auth=true",
	];

	maintain("native-auth", options, native_round_trip)
}

async fn native_round_trip(services: &Services) -> Result {
	// The dependency on identity_provider is broken: the OIDC server is up.
	let oidc = services.oauth.get_server()?;

	let issuer = oidc.issuer_url()?;
	if !issuer.starts_with("https://localhost") {
		return Err!("unexpected issuer: {issuer}");
	}

	let user_id = UserId::parse_with_server_name("nativealice", services.globals.server_name())?;
	services
		.users
		.full_register(Register {
			user_id: Some(&user_id),
			password: Some("a-strong-test-password"),
			..Default::default()
		})
		.await?;

	// The native submit handler authenticates, mints a login token, and lets
	// _complete consume it; exercise that token tail directly.
	let token = "native-auth-test-login-token";
	let _expires_in =
		services
			.users
			.create_login_token(&user_id, token, LoginTokenPurpose::Complete);

	let resolved = services
		.users
		.find_from_login_token(token, LoginTokenPurpose::Complete)
		.await?;

	if resolved != user_id {
		return Err!("login token resolved to the wrong user: {resolved}");
	}

	Ok(())
}
