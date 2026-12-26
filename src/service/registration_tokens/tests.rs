use std::iter::repeat_n;

use tuwunel_core::{Result, config::Figment};

use super::{Service, TokenExpires};
use crate::test_utils::fixture;

const NEVER: TokenExpires = TokenExpires { max_uses: None, max_age: None };

/// A new token follows the specification's grammar, given or generated.
///
/// A refused one is not stored.
#[tokio::test]
async fn new_tokens_follow_the_grammar() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let tokens = &fixture.services.registration_tokens;
	let longest: String = repeat_n('a', 64).collect();
	let too_long = format!("{longest}a");

	for token in ["~", "Az09._~-", &longest] {
		let (created, _) = tokens
			.create_token(Some(token), Some(0), NEVER)
			.await?;

		assert_eq!(created, token);
		assert!(tokens.is_token_valid(token).await.is_ok(), "{token:?}");
	}

	for token in ["", "a b", "a&b", "ä", &too_long] {
		assert_invalid(tokens, Some(token), None).await;
		assert!(tokens.is_token_valid(token).await.is_err(), "{token:?} was stored");
	}

	for length in [1, 64] {
		let (created, _) = tokens
			.create_token(None, Some(length), NEVER)
			.await?;

		assert_eq!(created.len(), length);
	}

	for length in [0, 65, usize::MAX] {
		assert_invalid(tokens, None, Some(length)).await;
	}

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn assert_invalid(tokens: &Service, token: Option<&str>, length: Option<usize>) {
	let error = tokens
		.create_token(token, length, NEVER)
		.await
		.expect_err("a token outside the grammar");

	assert_eq!(error.status_code().as_u16(), 400, "{token:?} {length:?}: {error}");
	assert!(error.to_string().contains("M_INVALID_PARAM"), "{token:?} {length:?}: {error}");
}

/// A token outside the grammar goes on working where it already exists.
///
/// One stored before the grammar was checked can still be changed and revoked,
/// and one in the configuration is accepted.
#[tokio::test]
async fn existing_tokens_keep_working() -> Result {
	const STORED: &str = "stored & kept";
	const CONFIGURED: &str = "configured&kept";

	let config = Figment::new().merge(("registration.token", CONFIGURED));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let tokens = &fixture.services.registration_tokens;

	tokens.db.save_token(STORED, NEVER).await?;

	for token in [STORED, CONFIGURED] {
		tokens.is_token_valid(token).await?;
		tokens.try_consume(token).await?;
	}

	let limited = TokenExpires { max_uses: Some(5), ..NEVER };
	let updated = tokens.update_token(STORED, limited).await?;

	assert_eq!(updated.expires.max_uses, Some(5));
	tokens.revoke_token(STORED).await?;
	assert!(tokens.is_token_valid(STORED).await.is_err());

	Ok(())
}
