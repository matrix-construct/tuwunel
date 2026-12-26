use futures::{FutureExt, future::try_join};
use reqwest::Url;
use ruma::{
	OwnedTransactionId,
	api::appservice::{
		Registration, ping::send_ping::v1::Request as PingRequest,
		query::query_room_alias::v1::Request as AliasRequest,
	},
	owned_room_alias_id,
};
use tokio::net::TcpListener;
use tuwunel_core::{Result, config::Figment, err};

use super::registration;
use crate::test_utils::{Warnings, exchange, listen, loaded_fixture};

/// What one request carried of the token.
///
/// The two forms are kept as sent, so that a test decodes the address itself.
struct Received {
	/// The address as sent, in its encoded form.
	target: String,

	/// The value of the `Authorization` header.
	header: String,
}

const PLAIN: &str = "Plain-token_0.9";

/// A token reaches the bridge unchanged in the header and the address alike.
///
/// The address is encoded, so it is compared as the bridge decodes it. That of a
/// token which needs no encoding is compared as sent.
#[tokio::test]
async fn a_token_reaches_the_bridge_whole() -> Result {
	let Some(fixture) = loaded_fixture(Figment::new()).await? else {
		return Ok(());
	};

	let appservice = &fixture.services.appservice;
	let (listener, url) = listen().await?;

	for token in [PLAIN, "a+b", "a/b=~", "a&b#c%41", "a b", "a\"<b>"] {
		let registration = with_token(&url, token);
		let query = appservice.send_request(registration.clone(), query());
		let (_, query) = try_join(query, receive(&listener)).await?;
		let ping = appservice.ping(registration, ping());
		let ((), ping) = try_join(ping, receive(&listener)).await?;

		for Received { target, header } in [&query, &ping] {
			let address = Url::parse(&format!("{url}{target}"))?;
			let sent: Vec<_> = address.query_pairs().collect();

			assert_eq!(header, &format!("Bearer {token}"));
			assert_eq!(sent, [("access_token".into(), token.into())], "{target}");
		}

		if token == PLAIN {
			let alias = "/_matrix/app/v1/rooms/%23room:localhost";

			assert_eq!(query.target, format!("{alias}?access_token={PLAIN}"));
			assert_eq!(ping.target, format!("/_matrix/app/v1/ping?access_token={PLAIN}"));
		}
	}

	Ok(())
}

/// A token that no header can carry fails its own request and nothing else.
///
/// Nothing is sent. One warning names the bridge, and neither it nor the error
/// shows the token.
#[tokio::test]
async fn a_token_no_header_can_carry_fails_alone() -> Result {
	let Some(fixture) = loaded_fixture(Figment::new()).await? else {
		return Ok(());
	};

	let appservice = &fixture.services.appservice;
	let (listener, url) = listen().await?;
	let registration = with_token(&url, "secret\nbreak");

	let warnings = Warnings::capture();
	let query = appservice
		.send_request(registration.clone(), query())
		.await
		.expect_err("the query cannot be built");

	assert_eq!(warnings.count(), 1);

	let ping = appservice
		.ping(registration, ping())
		.await
		.expect_err("the ping cannot be built");

	assert_eq!(warnings.count(), 2);
	assert!(warnings.warned("appservice", "bridge"));
	assert!(!warnings.contain("secret"));

	for error in [query, ping] {
		assert!(!format!("{error} {error:?}").contains("secret"), "{error}");
	}

	assert!(listener.accept().now_or_never().is_none(), "a request was sent");

	Ok(())
}

fn with_token(url: &str, token: &str) -> Registration {
	Registration {
		hs_token: token.to_owned(),
		..registration(Some(url), &[])
	}
}

fn query() -> AliasRequest {
	AliasRequest {
		room_alias: owned_room_alias_id!("#room:localhost"),
	}
}

#[tracing::instrument(level = "debug", skip_all)]
async fn receive(listener: &TcpListener) -> Result<Received> {
	let head = exchange(listener).await?;
	let target = head
		.split(' ')
		.nth(1)
		.ok_or_else(|| err!("no address in {head}"))?;

	let header = head
		.lines()
		.filter_map(|line| line.split_once(": "))
		.find(|(name, _)| name.eq_ignore_ascii_case("authorization"))
		.map(|(_, value)| value)
		.ok_or_else(|| err!("no token in {head}"))?;

	Ok(Received {
		target: target.to_owned(),
		header: header.to_owned(),
	})
}

fn ping() -> PingRequest {
	PingRequest {
		transaction_id: Some(OwnedTransactionId::from("ping")),
	}
}
