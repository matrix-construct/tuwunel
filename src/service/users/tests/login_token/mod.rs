//! A login token is accepted only by the page it was issued for.
//!
//! A row stored before tokens named their page stays in storage and works
//! nowhere, and an expired token is removed when presented at its own page.

use std::{fmt::Display, pin::pin};

use futures::poll;
use ruma::user_id;
use tuwunel_core::{Result, config::Figment, utils::millis_since_unix_epoch};

use crate::{
	test_utils::fixture,
	users::{LoginTokenId, LoginTokenPurpose, Service},
};

const PURPOSES: [LoginTokenPurpose; 5] = [
	LoginTokenPurpose::Login,
	LoginTokenPurpose::Complete,
	LoginTokenPurpose::Account,
	LoginTokenPurpose::Device,
	LoginTokenPurpose::Confirm,
];

const MINUTE: u64 = 60_000;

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

/// A confirmation ticket lasts at least as long as a login token when issued.
///
/// It lives ten minutes, or a login token's lifetime where that is longer. A
/// press caps what is left at a login token's lifetime, and never adds to it.
#[tokio::test]
async fn ticket_outlives_a_login_token() -> Result { ticket(MINUTE, 10 * MINUTE).await }

/// A login token configured to live longer sets the ticket's lifetime.
///
/// The operator gave people that time, and the ticket must not shorten it.
#[tokio::test]
async fn ticket_follows_a_longer_lifetime() -> Result { ticket(30 * MINUTE, 30 * MINUTE).await }

#[tracing::instrument(level = "debug", skip_all)]
async fn ticket(token_ttl: u64, issued: u64) -> Result {
	let config = Figment::new().merge(("authentication.login.token_ttl", token_ttl));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let users = &fixture.services.users;
	let user_id = user_id!("@ticket:localhost");
	let purpose = LoginTokenPurpose::Confirm;
	let idp = Some("ticket-idp");
	let lifetime = users.create_login_token_with_provider(user_id, "ticket", idp, purpose);
	let (created, _) = users.read_login_token("ticket", purpose).await?;

	assert_eq!(lifetime, issued);

	let now = millis_since_unix_epoch();
	let login = users.release_login_ticket("ticket").await?;
	let (pressed, _) = users.read_login_token("ticket", purpose).await?;

	let latest = now
		.saturating_add(token_ttl)
		.saturating_add(MINUTE / 2);

	assert_eq!(login.user_id, user_id);
	assert_eq!(login.idp_id.as_deref(), idp);
	assert!(pressed <= created, "a press gave the ticket time");
	assert!(pressed <= latest);

	users.put_login_token("ending", now.saturating_add(MINUTE / 2), user_id, idp, purpose);
	users.release_login_ticket("ending").await?;

	let (ending, _) = users.read_login_token("ending", purpose).await?;

	assert_eq!(ending, now.saturating_add(MINUTE / 2), "a press gave the ticket time");

	overlapping_press(users, now.saturating_add(MINUTE / 2)).await?;

	Ok(())
}

/// A press that waited for another one keeps the expiry the other left.
///
/// The first press shortens the ticket, so reading it before the wait would
/// lengthen it again.
#[tracing::instrument(level = "debug", skip_all)]
async fn overlapping_press(users: &Service, shortened: u64) -> Result {
	let user_id = user_id!("@ticket:localhost");
	let purpose = LoginTokenPurpose::Confirm;
	let _lifetime = users.create_login_token(user_id, "overlapping", purpose);
	let earlier = users
		.login_token_mutex
		.lock(&LoginTokenId::from("overlapping"))
		.await;

	let mut later = pin!(users.release_login_ticket("overlapping"));

	assert!(poll!(later.as_mut()).is_pending(), "a press did not wait for another");

	users.put_login_token("overlapping", shortened, user_id, None, purpose);
	drop(earlier);
	later.await?;

	let (left, _) = users
		.read_login_token("overlapping", purpose)
		.await?;

	assert_eq!(left, shortened, "a press gave the ticket time");

	Ok(())
}

fn assert_refused<T>(result: Result<T>, expected: &str, case: impl Display) {
	let Err(error) = result else {
		panic!("{case}: accepted");
	};

	assert!(error.to_string().contains(expected), "{case}: {error}");
}
