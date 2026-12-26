use super::{check_with_captured_logs, config_from_toml};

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
