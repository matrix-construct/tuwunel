#![cfg(test)]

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
use tuwunel_service::{Services, oauth::Session, users::PASSWORD_SENTINEL};

use self::maintain::maintain;

#[path = "fixture/maintain.rs"]
mod maintain;

#[test]
fn sentinel_password_does_not_bypass_uiaa() -> Result {
	maintain("test-uiaa-sentinel", [], exercise)
}

async fn exercise(services: &Services) -> Result {
	let user_id = UserId::parse_with_server_name("alice", services.globals.server_name())?;

	services
		.users
		.create(&user_id, Some(PASSWORD_SENTINEL), Some("sso"))
		.await?;

	let info = UiaaInfo {
		flows: vec![AuthFlow::new(vec![AuthType::Password])],
		..Default::default()
	};

	password_requires_client_address(services, &user_id, &info).await?;

	if try_wrong_password(services, &user_id, &info).await? {
		return Err!("a password sentinel must not satisfy UIAA without an OAuth session");
	}

	services
		.oauth
		.sessions
		.put(&Session {
			sess_id: Some("oauth-session".to_owned()),
			user_id: Some(user_id.clone()),
			..Default::default()
		})
		.await;

	if try_wrong_password(services, &user_id, &info).await? {
		return Err!("a password sentinel must not satisfy UIAA with an OAuth session");
	}

	Ok(())
}

async fn password_requires_client_address(
	services: &Services,
	user_id: &UserId,
	info: &UiaaInfo,
) -> Result {
	let password = Password::new(
		UserIdentifier::Matrix(MatrixUserIdentifier::new(user_id.localpart().to_owned())),
		"wrong-password".to_owned(),
	);

	let auth = AuthData::Password(password);

	let error = services
		.uiaa
		.try_auth(user_id, "ALICEDEVICE".into(), &auth, info, None)
		.await
		.expect_err("password UIAA must require a client address");

	assert!(
		error
			.to_string()
			.contains("Missing client address")
	);

	Ok(())
}

async fn try_wrong_password(
	services: &Services,
	user_id: &UserId,
	info: &UiaaInfo,
) -> Result<bool> {
	let password = Password::new(
		UserIdentifier::Matrix(MatrixUserIdentifier::new(user_id.localpart().to_owned())),
		"wrong-password".to_owned(),
	);

	let auth = AuthData::Password(password);

	services
		.uiaa
		.try_auth(user_id, "ALICEDEVICE".into(), &auth, info, Some([192, 0, 2, 1].into()))
		.await
		.map(|(worked, _)| worked)
}
