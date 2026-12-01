use reqwest::header::{COOKIE, HeaderMap};
use serde_json::json;

use super::*;

const STATE: &str = "sess";
const NONCE: &str = "nonce";

fn apple_session_with_claims(claims: &serde_json::Value) -> Session {
	let payload = b64.encode(serde_json::to_vec(claims).expect("serialize claims"));

	Session {
		id_token: Some(format!("header.{payload}.signature")),
		..Default::default()
	}
}

#[test]
fn decode_apple_userinfo_from_id_token_extracts_expected_claims() {
	let session = apple_session_with_claims(&json!({
		"sub": "apple-user-123",
		"email": "alice@example.com",
		"name": "Alice Example",
		"given_name": "Alice",
		"family_name": "Example"
	}));

	let userinfo =
		decode_apple_userinfo_from_id_token(&session).expect("decode Apple id_token claims");

	assert_eq!(userinfo.sub, "apple-user-123");
	assert_eq!(userinfo.email.as_deref(), Some("alice@example.com"));
	assert_eq!(userinfo.preferred_username.as_deref(), Some("alice"));
	assert_eq!(userinfo.username.as_deref(), Some("alice"));
	assert!(userinfo.names_from_email, "both names are the email localpart");
	assert_eq!(userinfo.name.as_deref(), Some("Alice Example"));
	assert_eq!(userinfo.given_name.as_deref(), Some("Alice"));
	assert_eq!(userinfo.family_name.as_deref(), Some("Example"));
}

#[test]
fn decode_apple_userinfo_from_id_token_requires_sub_claim() {
	let session = apple_session_with_claims(&json!({
		"email": "alice@example.com"
	}));

	let error =
		decode_apple_userinfo_from_id_token(&session).expect_err("missing sub claim should fail");

	let message = format!("{error}");
	assert!(message.contains("sub claim"), "unexpected error: {message}");
}

#[test]
fn decode_apple_userinfo_from_id_token_requires_id_token() {
	let session = Session::default();

	let error =
		decode_apple_userinfo_from_id_token(&session).expect_err("missing id_token should fail");

	let message = format!("{error}");
	assert!(message.contains("Missing Apple id_token"), "unexpected error: {message}");
}

#[test]
fn decode_apple_userinfo_from_id_token_rejects_invalid_payload() {
	let session = Session {
		id_token: Some("header.!.signature".to_owned()),
		..Default::default()
	};

	let error = decode_apple_userinfo_from_id_token(&session)
		.expect_err("invalid id_token payload should fail");

	let message = format!("{error}");
	assert!(message.contains("invalid base64"), "unexpected error: {message}");
}

#[test]
fn grant_session_cookie_path_uses_the_callback_path() {
	let callback = Url::parse("https://matrix.example/_tuwunel/sso/callback/tuwunel_abc")
		.expect("valid URL");

	assert_eq!(grant_session_cookie_path(Some(&callback)), "/_tuwunel/sso/callback/tuwunel_abc");
	assert_eq!(grant_session_cookie_path(None), "/");
}

#[test]
fn grant_session_removal_cookie_path_matches_the_set_cookie_path() {
	let provider = authentik_provider();
	let grant = grant_cookie(&provider, "https://client.example/return");
	let set_cookie = grant_session_cookie(&grant, &provider).expect("grant session cookie");
	let set = Cookie::parse_encoded(set_cookie.as_str()).expect("valid set cookie");
	let removal = Cookie::build((GRANT_SESSION_COOKIE, EMPTY))
		.path(grant_session_cookie_path(provider.callback_url.as_ref()))
		.removal()
		.build();

	assert_eq!(set.path(), removal.path());
	assert_eq!(
		(set.secure(), set.http_only(), set.same_site()),
		(Some(true), Some(true), Some(SameSite::None))
	);

	assert!(
		removal
			.to_string()
			.contains("Path=/_tuwunel/sso/callback/tuwunel_abc"),
		"unexpected removal cookie: {removal}"
	);
}

fn authentik_provider() -> Provider {
	serde_json::from_value(json!({
		"brand": "authentik",
		"client_id": "tuwunel_abc",
		"callback_url": "https://matrix.example/_tuwunel/sso/callback/tuwunel_abc",
	}))
	.expect("valid provider")
}

fn grant_cookie<'a>(provider: &'a Provider, redirect_uri: &'a str) -> GrantCookie<'a> {
	GrantCookie {
		client_id: provider.client_id.as_str().into(),
		state: STATE.into(),
		nonce: NONCE.into(),
		redirect_uri: redirect_uri.into(),
	}
}

#[test]
fn grant_session_cookie_survives_a_redirect_url_repeating_its_keys() {
	let redirect_uri = "https://client.example/return?next=%2Froom%2B1&state=abc&client_id=x&nonce=y&redirect_uri=z";
	let provider = authentik_provider();
	let grant = grant_cookie(&provider, redirect_uri);
	let session = Session {
		cookie_nonce: Some(NONCE.to_owned()),
		..Default::default()
	};

	let set_cookie = grant_session_cookie(&grant, &provider).expect("grant session cookie");
	let (pair, _) = set_cookie
		.split_once(';')
		.expect("cookie attributes");

	let header = HeaderValue::from_str(pair).expect("valid header value");
	let cookies = CookieJar::from_headers(&HeaderMap::from_iter([(COOKIE, header)]));

	let expected = to_form_string(&grant).expect("serialize");
	let echoed = cookies
		.get(GRANT_SESSION_COOKIE)
		.map(Cookie::value);

	assert_eq!(echoed, Some(expected.as_str()));

	validate_session_cookie(&cookies, &provider, &session, STATE).expect("cookie validates");
}

#[test]
fn login_token_replaces_any_already_on_the_destination() {
	let cases = [
		("https://client.example/cb", "https://client.example/cb?loginToken=new"),
		(
			"https://client.example/cb?state=s",
			"https://client.example/cb?state=s&loginToken=new",
		),
		(
			"https://client.example/cb?loginToken=old&state=s",
			"https://client.example/cb?state=s&loginToken=new",
		),
		(
			"https://client.example/cb?state=s&loginToken=old",
			"https://client.example/cb?state=s&loginToken=new",
		),
		(
			"https://client.example/cb?loginToken=a&state=s&loginToken=b",
			"https://client.example/cb?state=s&loginToken=new",
		),
		(
			"https://client.example/cb?q=a%20b&flag",
			"https://client.example/cb?q=a%20b&flag&loginToken=new",
		),
		(
			"https://client.example/cb?login%54oken=old&q=a%20b&flag",
			"https://client.example/cb?q=a%20b&flag&loginToken=new",
		),
		(
			"https://client.example/cb?loginToken=old#top",
			"https://client.example/cb?loginToken=new#top",
		),
	];

	// Every row is checked before failing, so one run reports each wrong row.
	let wrong: Vec<_> = cases
		.into_iter()
		.map(|(destination, expected)| {
			let url = Url::parse(destination).expect("destination URL");

			(with_login_token(url, "new"), expected)
		})
		.filter(|(actual, expected)| actual != expected)
		.collect();

	assert!(wrong.is_empty(), "{wrong:#?}");
}
