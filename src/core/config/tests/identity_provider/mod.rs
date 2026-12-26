use super::{check_with_captured_logs, config_from_toml};
use crate::utils::string::is_opaque_id;

const SETTINGS: [&str; 7] = [
	"issuer_url",
	"discovery_url",
	"authorization_url",
	"token_url",
	"revocation_url",
	"introspection_url",
	"userinfo_url",
];

const WARNING: &str = "reached over plain HTTP";

/// The ID clients are given for the client ID `a:b`.
///
/// It is the SHA-256 digest in URL-safe base64, spelled out to keep the form
/// from changing between releases, which would change the ID clients have saved.
const DIGEST: &str = "Z4OjHqv2jMwGYPk1wIJigr3SJB86gKny0Q1Zrqnrtdg";

#[test]
fn a_plain_http_provider_url_is_warned_about() {
	let quiet = logs_with(None);

	assert!(!quiet.contains(WARNING), "{quiet}");

	for setting in SETTINGS {
		let logs = logs_with(Some(setting));

		assert_eq!(logs.matches(WARNING).count(), 1, "{setting}: {logs}");
		assert!(logs.contains(&format!("setting=\"{setting}\"")), "{setting}: {logs}");
		assert!(logs.contains("provider=\"idp\""), "{setting}: {logs}");
		assert!(!logs.contains("hunter2"), "{setting} leaked its password: {logs}");
	}
}

#[test]
fn a_brand_outside_the_grammar_is_warned_about() {
	const WARNING: &str = "`brand` is not sent to clients";

	for (brand, warned) in [("Keycloak", false), ("my-corp", false), ("My Corp", true)] {
		let toml = format!(
			"[[global.identity_provider]]\nbrand = \"{brand}\"\nclient_id = \"idp\"\n\
			 client_secret = \"secret\"\nissuer_url = \"https://sso.example\"\n"
		);

		let config = config_from_toml(&toml).expect("the provider loads");
		let (result, logs) = check_with_captured_logs(&config);

		result.expect("any brand is accepted");
		assert_eq!(logs.contains(WARNING), warned, "{brand}: {logs}");
	}
}

#[test]
fn a_client_id_outside_the_grammar_is_listed_as_its_digest() {
	const NOTE: &str = "is listed to clients under the `published` ID";

	let longest = "a".repeat(255);
	let overlong = "a".repeat(256);

	for (client_id, published) in [
		("tuwunel", Some("tuwunel")),
		("1-a.apps_b~c", Some("1-a.apps_b~c")),
		(&longest, Some(longest.as_str())),
		("a:b", Some(DIGEST)),
		("a@b", None),
		(&overlong, None),
	] {
		let toml = format!(
			"[[global.identity_provider]]\nbrand = \"keycloak\"\nclient_id = \
			 \"{client_id}\"\nclient_secret = \"secret\"\nissuer_url = \"https://sso.example\"\n"
		);

		let config = config_from_toml(&toml).expect("the provider loads");
		let (result, logs) = check_with_captured_logs(&config);
		let provider = config
			.identity_provider
			.values()
			.next()
			.expect("the provider is configured");

		let id = provider.published_id();

		result.expect("any client ID is accepted");
		assert_eq!(provider.id(), client_id);
		assert!(is_opaque_id(&id), "{client_id}: {id}");
		assert_eq!(logs.contains(NOTE), id != client_id, "{client_id}: {logs}");
		assert_eq!(id == DIGEST, client_id == "a:b", "{client_id}: {id}");

		if let Some(published) = published {
			assert_eq!(id, published, "{client_id}");
		}
	}
}

#[test]
fn an_icon_that_is_no_mxc_address_is_left_out() {
	const WARNING: &str = "`icon` is not sent to clients";

	for (icon, sent) in [
		("mxc://example.com/icon", true),
		("https://example.com/icon.png", false),
		("mxc://example.com", false),
		("", false),
	] {
		let toml = format!(
			"[[global.identity_provider]]\nbrand = \"keycloak\"\nclient_id = \"idp\"\nicon = \
			 \"{icon}\"\nclient_secret = \"secret\"\nissuer_url = \"https://sso.example\"\n"
		);

		let config = config_from_toml(&toml).expect("the provider loads");
		let (result, logs) = check_with_captured_logs(&config);
		let provider = config
			.identity_provider
			.values()
			.next()
			.expect("the provider is configured");

		result.expect("any icon is accepted");
		assert_eq!(provider.published_icon().is_some(), sent, "{icon}");
		assert_eq!(logs.contains(WARNING), !sent, "{icon}: {logs}");
	}
}

fn logs_with(plain: Option<&str>) -> String {
	let urls = SETTINGS.map(|setting| {
		let scheme = if plain == Some(setting) { "http" } else { "https" };

		format!("{setting} = \"{scheme}://user:hunter2@sso.example/{setting}\"\n")
	});

	let toml = format!(
		"[[global.identity_provider]]\nbrand = \"keycloak\"\nclient_id = \"idp\"\nclient_secret \
		 = \"secret\"\n{}",
		urls.concat()
	);

	let config = config_from_toml(&toml).expect("the provider loads");
	let (result, logs) = check_with_captured_logs(&config);

	result.expect("a plain HTTP provider is accepted");

	logs
}
