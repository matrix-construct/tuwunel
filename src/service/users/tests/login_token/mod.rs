//! A login token is accepted only by the page it was issued for.
//!
//! A row stored before tokens named their page stays in storage and works
//! nowhere, and an expired token is removed when presented at its own page.

use std::fmt::Display;

use ruma::user_id;
use tuwunel_core::{Result, config::Figment, utils::millis_since_unix_epoch};

use crate::{test_utils::fixture, users::LoginTokenPurpose};

const PURPOSES: [LoginTokenPurpose; 4] = [
	LoginTokenPurpose::Login,
	LoginTokenPurpose::Complete,
	LoginTokenPurpose::Account,
	LoginTokenPurpose::Device,
];

const UNRECOGNISED: &str = "Login token is unrecognised";

/// A login token works only at the page it was issued for.
///
/// Every other page refuses it as an unknown token is refused, peeking or
/// consuming, and leaves it in place; its own page then peeks at it and
/// consumes it once.
#[tokio::test]
async fn works_only_where_issued() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let users = &fixture.services.users;
	let user_id = user_id!("@token-purpose:localhost");

	for issued in PURPOSES {
		let token = issued.as_str();
		let _expires_in = users.create_login_token(user_id, token, issued);

		for presented in PURPOSES
			.into_iter()
			.filter(|presented| presented.ne(&issued))
		{
			let peeked = users.peek_login_token(token, presented).await;
			let consumed = users
				.find_from_login_token(token, presented)
				.await;

			assert_refused(
				peeked,
				UNRECOGNISED,
				format_args!("{issued:?} peeked as {presented:?}"),
			);

			assert_refused(
				consumed,
				UNRECOGNISED,
				format_args!("{issued:?} taken as {presented:?}"),
			);
		}

		assert_eq!(users.peek_login_token(token, issued).await?, user_id);
		assert_eq!(users.find_from_login_token(token, issued).await?, user_id);

		let again = users.find_from_login_token(token, issued).await;

		assert_refused(again, UNRECOGNISED, format_args!("{issued:?} consumed twice"));
	}

	Ok(())
}

/// A token stored before tokens named their page works at no page, and stays.
///
/// Each earlier shape of the row, with or without a provider, is refused at
/// every page as an unknown token is.
#[tokio::test]
async fn missing_purpose_is_refused_everywhere() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let users = &fixture.services.users;
	let user_id = user_id!("@token-unnamed:localhost");
	let tokens = &users.db.logintoken_expiresatuserid;
	let expires_at = millis_since_unix_epoch().saturating_add(60_000);

	tokens.raw_put("before-provider", (expires_at, user_id));
	tokens.raw_put("with-provider", (expires_at, user_id, Some("idp")));
	tokens.raw_put("without-provider", (expires_at, user_id, None::<&str>));

	for token in ["before-provider", "with-provider", "without-provider"] {
		for presented in PURPOSES {
			let peeked = users.peek_login_token(token, presented).await;
			let consumed = users
				.find_from_login_token(token, presented)
				.await;

			assert_refused(peeked, UNRECOGNISED, format_args!("{token} peeked as {presented:?}"));
			assert_refused(
				consumed,
				UNRECOGNISED,
				format_args!("{token} taken as {presented:?}"),
			);
		}

		assert!(tokens.get(token).await.is_ok(), "{token} was removed");
	}

	Ok(())
}

/// An expired token is refused as expired at its own page, and removed.
///
/// Another page refuses it as an unknown token first, leaving it in place.
#[tokio::test]
async fn expiry_removes_token_at_issuing_page() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let users = &fixture.services.users;
	let user_id = user_id!("@token-expired:localhost");
	let tokens = &users.db.logintoken_expiresatuserid;
	let issued = LoginTokenPurpose::Account;

	tokens.raw_put("expired", (1_u64, user_id, None::<&str>, issued.as_str()));

	let elsewhere = users
		.peek_login_token("expired", LoginTokenPurpose::Login)
		.await;

	assert_refused(elsewhere, UNRECOGNISED, "expired token at another page");
	assert!(tokens.get("expired").await.is_ok(), "another page removed the token");

	let refused = users.peek_login_token("expired", issued).await;

	assert_refused(refused, "Login token is expired", "expired token at its page");
	assert!(tokens.get("expired").await.is_err(), "expired token kept");

	Ok(())
}

fn assert_refused<T>(result: Result<T>, expected: &str, case: impl Display) {
	let Err(error) = result else {
		panic!("{case}: accepted");
	};

	assert!(error.to_string().contains(expected), "{case}: {error}");
}
