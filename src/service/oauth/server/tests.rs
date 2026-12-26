use std::io::{Error as IoError, ErrorKind as IoErrorKind};

use tuwunel_core::{Error, Result, config::Figment, result::NotFound};
use url::Url;

use super::{
	ReturnPage::{self, Account, Complete, Device},
	narrow_scope,
	signing_key::{SIGNING_KEY_DB_KEY, adopt_signing_key, init_signing_key},
};
use crate::test_utils::fixture;

const ISSUER: &str = "https://matrix.example/";

#[test]
fn narrow_scope_keeps_known_drops_unknown() {
	let requested = "openid urn:matrix:client:api:* urn:matrix:client:device:ABCDEFGHIJ custom:x";

	let (granted, device) = narrow_scope(requested, false).expect("narrows");

	assert_eq!(granted, "openid urn:matrix:client:api:* urn:matrix:client:device:ABCDEFGHIJ");
	assert_eq!(device.as_deref(), Some("ABCDEFGHIJ"));
}

#[test]
fn narrow_scope_strict_rejects_unknown() {
	let scope = "openid urn:matrix:client:api:* custom:x";

	narrow_scope(scope, true).unwrap_err();
	narrow_scope(scope, false).unwrap();
}

#[test]
fn narrow_scope_accepts_unstable_device_spelling() {
	let scope = "urn:matrix:org.matrix.msc2967.client:api:* \
	             urn:matrix:org.matrix.msc2967.client:device:DEV0123456";

	let (_granted, device) = narrow_scope(scope, false).expect("narrows");

	assert_eq!(device.as_deref(), Some("DEV0123456"));
}

#[test]
fn narrow_scope_rejects_two_device_scopes() {
	let two = "urn:matrix:client:api:* urn:matrix:client:device:AAAAAAAAAA \
	           urn:matrix:client:device:BBBBBBBBBB";

	narrow_scope(two, false).unwrap_err();
}

#[test]
fn narrow_scope_accepts_base64_device_id() {
	let scope = "urn:matrix:client:api:* \
	             urn:matrix:client:device:wjLpTLRqbqBzLs63aYaEv2Boi6cFEbbM/V+afGmU5+0";

	let (_granted, device) = narrow_scope(scope, false).expect("narrows");

	assert_eq!(device.as_deref(), Some("wjLpTLRqbqBzLs63aYaEv2Boi6cFEbbM/V+afGmU5+0"));
}

#[test]
fn narrow_scope_rejects_invalid_device_id() {
	for id in ["", "bad\"id", "bad\\id"] {
		let scope = format!("urn:matrix:client:api:* urn:matrix:client:device:{id}");

		narrow_scope(&scope, false).unwrap_err();
	}
}

#[test]
fn narrow_scope_requires_the_whole_client_api() {
	for scope in [
		"",
		"openid",
		"urn:matrix:client:device:ABCDEFGHIJ",
		"urn:matrix:client:api:",
		"urn:matrix:client:api:read:*",
	] {
		narrow_scope(scope, false).unwrap_err();
	}

	for scope in ["urn:matrix:client:api:*", "urn:matrix:org.matrix.msc2967.client:api:*"] {
		let (granted, _) = narrow_scope(scope, true).expect("one spelling is enough");

		assert_eq!(granted, scope);
	}
}

#[test]
fn narrow_scope_drops_a_partial_api_scope() {
	let scope = "urn:matrix:client:api:read:* urn:matrix:client:api:*";
	let (granted, _) = narrow_scope(scope, false).expect("narrows");

	assert_eq!(granted, "urn:matrix:client:api:*");
	narrow_scope(scope, true).unwrap_err();
}

#[test]
fn return_page_names_each_page_whatever_its_query() {
	let cases = [
		("https://matrix.example/_tuwunel/oidc/_complete", Complete),
		("https://matrix.example/_tuwunel/oidc/_complete?oidc_req_id=r", Complete),
		("https://matrix.example/_tuwunel/oidc/account_callback", Account),
		(
			"https://matrix.example/_tuwunel/oidc/account_callback?action=a&device_id=D",
			Account,
		),
		("https://matrix.example/_tuwunel/oidc/device_callback", Device),
		(
			"https://matrix.example/_tuwunel/oidc/device_callback?user_code=BCDF-GHJK",
			Device,
		),
		("https://matrix.example/_tuwunel/oidc/_complete#fragment", Complete),
	];

	for (url, page) in cases {
		assert_eq!(matched(ISSUER, url), Some(page), "{url}");
	}
}

#[test]
fn return_page_follows_an_issuer_path() {
	let pages = [
		("_tuwunel/oidc/_complete", Complete),
		("_tuwunel/oidc/account_callback", Account),
		("_tuwunel/oidc/device_callback", Device),
	];

	for issuer in ["https://matrix.example/base/", "https://matrix.example/base"] {
		for (path, page) in pages {
			let under = format!("https://matrix.example/base/{path}");
			let root = format!("https://matrix.example/{path}");

			assert_eq!(matched(issuer, &under), Some(page), "{issuer} {path}");
			assert_eq!(matched(issuer, &root), None, "{issuer} {path}");
		}
	}
}

#[test]
fn return_page_refuses_every_other_address() {
	let cases = [
		"https://matrix.example/",
		"https://matrix.example/reports/authored.html",
		"https://matrix.example/_tuwunel/oidc/_complete/",
		"https://matrix.example/_tuwunel/oidc/_complete/more",
		"https://matrix.example/_tuwunel/oidc/_completed",
		"https://matrix.example//_tuwunel/oidc/_complete",
		"https://matrix.example/_tuwunel//oidc/_complete",
		"https://matrix.example/_TUWUNEL/oidc/_complete",
		"https://matrix.example/_tuwunel/oidc/%5Fcomplete",
		"http://matrix.example/_tuwunel/oidc/_complete",
		"http://matrix.example:443/_tuwunel/oidc/_complete",
		"https://matrix.example:8443/_tuwunel/oidc/_complete",
		"https://other.example/_tuwunel/oidc/_complete",
		"https://sub.matrix.example/_tuwunel/oidc/_complete",
	];

	for url in cases {
		assert_eq!(matched(ISSUER, url), None, "{url}");
	}
}

// The decision and the redirect read one parsed URL, so its parse decides.
#[test]
fn return_page_judges_the_parsed_url() {
	let cases = [
		("https://matrix.example/reports/../_tuwunel/oidc/_complete", Some(Complete)),
		("https://matrix.example/_tuwunel/oidc/./_complete", Some(Complete)),
		("https://matrix.example/x/%2e%2e/_tuwunel/oidc/_complete", Some(Complete)),
		("https://matrix.example\\_tuwunel\\oidc\\_complete", Some(Complete)),
		("https://MATRIX.example:443/_tuwunel/oidc/_complete", Some(Complete)),
		("https://matrix.example/_tuwunel/oidc/_complete%2F..", None),
	];

	for (url, page) in cases {
		assert_eq!(matched(ISSUER, url), page, "{url}");
	}
}

#[test]
fn return_page_needs_an_http_issuer() {
	let url = "ftp://matrix.example/_tuwunel/oidc/_complete";

	assert_eq!(matched("ftp://matrix.example/", url), None);
}

#[test]
fn return_page_reads_only_the_issuer_path() {
	for issuer in [
		"https://matrix.example/_tuwunel/oidc/_complete?realm",
		"https://matrix.example/_tuwunel/oidc/_complete#realm",
	] {
		let own = "https://matrix.example/_tuwunel/oidc/_complete";
		let under = "https://matrix.example/_tuwunel/oidc/_complete/_tuwunel/oidc/_complete";

		assert_eq!(matched(issuer, own), None, "{issuer}");
		assert_eq!(matched(issuer, under), Some(Complete), "{issuer}");
	}

	assert_eq!(matched("https://matrix.example/?realm", "https://matrix.example/"), None);
}

#[test]
fn return_page_url_appends_its_path_and_query() {
	let url = Account
		.url("https://matrix.example/base/", [("action", "a b"), ("device_id", "D")])
		.expect("page URL");

	assert_eq!(
		url.as_str(),
		"https://matrix.example/base/_tuwunel/oidc/account_callback?action=a+b&device_id=D"
	);
}

/// Only an absent OIDC signing key is generated.
///
/// A stored key is loaded as it is; a failed read or an undecodable row fails
/// the load and keeps the row, so a fault never replaces the key.
#[tokio::test]
async fn only_an_absent_signing_key_is_generated() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let signingkey = &fixture.services.db["oidc_signingkey"];
	let read = || signingkey.get_blocking(SIGNING_KEY_DB_KEY);

	assert!(read().is_missing(), "no key is stored yet");

	let generated = init_signing_key(signingkey)?;
	let stored = read()?.to_vec();

	assert_eq!(init_signing_key(signingkey)?.key_id, generated.key_id, "the stored key loads");

	let fault = Error::Io(IoError::from(IoErrorKind::NotFound));
	let adopted = adopt_signing_key(signingkey, Err::<&[u8], _>(fault));

	assert!(adopted.is_err(), "a fault propagates");
	assert_eq!(*read()?, stored, "and keeps the key");

	signingkey.insert(SIGNING_KEY_DB_KEY, [0xFF_u8]);

	assert!(init_signing_key(signingkey).is_err(), "an undecodable key fails the load");
	assert_eq!(*read()?, [0xFF_u8], "and is kept");

	Ok(())
}

fn matched(issuer: &str, url: &str) -> Option<ReturnPage> {
	let parse = |url| Url::parse(url).expect("parsable URL");

	ReturnPage::matching(&parse(issuer), &parse(url))
}
