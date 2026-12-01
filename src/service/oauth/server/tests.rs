use url::Url;

use super::{
	ReturnPage::{self, Account, Complete, Device},
	narrow_scope,
};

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
	narrow_scope("openid custom:x", true).unwrap_err();
	narrow_scope("openid custom:x", false).unwrap();
}

#[test]
fn narrow_scope_accepts_unstable_device_spelling() {
	let scope = "urn:matrix:org.matrix.msc2967.client:device:DEV0123456";
	let (_granted, device) = narrow_scope(scope, false).expect("narrows");

	assert_eq!(device.as_deref(), Some("DEV0123456"));
}

#[test]
fn narrow_scope_rejects_two_device_scopes() {
	let two = "urn:matrix:client:device:AAAAAAAAAA urn:matrix:client:device:BBBBBBBBBB";

	narrow_scope(two, false).unwrap_err();
}

#[test]
fn narrow_scope_accepts_base64_device_id() {
	let scope = "urn:matrix:client:device:wjLpTLRqbqBzLs63aYaEv2Boi6cFEbbM/V+afGmU5+0";
	let (_granted, device) = narrow_scope(scope, false).expect("narrows");

	assert_eq!(device.as_deref(), Some("wjLpTLRqbqBzLs63aYaEv2Boi6cFEbbM/V+afGmU5+0"));
}

#[test]
fn narrow_scope_rejects_invalid_device_id() {
	narrow_scope("urn:matrix:client:device:bad\"id", false).unwrap_err();
	narrow_scope("urn:matrix:client:device:bad\\id", false).unwrap_err();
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

fn matched(issuer: &str, url: &str) -> Option<ReturnPage> {
	let parse = |url| Url::parse(url).expect("parsable URL");

	ReturnPage::matching(&parse(issuer), &parse(url))
}
