mod antispam;
mod baseline;
mod encryption;
mod hierarchy;
mod identity_provider;
mod livekit;
mod refresh_token;
mod registration_terms;
mod retired;
mod sso_callback;
mod support_contact;

use std::{
	cell::RefCell,
	env::temp_dir,
	fmt::Debug,
	fs::{remove_file, write},
	io::{Result as IoResult, Write},
	net::IpAddr,
	process::id,
	sync::{Arc, Mutex, Once},
};

use ::http::StatusCode;
use ::tracing::{level_filters::LevelFilter, subscriber::set_global_default};
use argon2::Params;
use figment::providers::Data;
use ipaddress::IPAddress;
use ruma::{
	RoomVersionId,
	api::error::{ErrorKind, IncompatibleRoomVersionErrorData},
};
use tracing_subscriber::fmt::{MakeWriter, fmt};

use super::*;
use crate::{
	config::{
		authentication::Argon2,
		check::reload,
		media::UrlPreview,
		proxy::{ProxySnapshot, parse_environment_proxy_url},
		regenerate::schema,
		rooms::PolicyServer,
	},
	matrix::MAX_PREV_EVENTS,
	utils::{
		hash::{password, verify_password},
		token_bucket::{Limit, TokenBuckets},
	},
};

const INVALID_LIVEKIT_URLS: [&str; 5] = [
	"livekit.example.org",
	"https:livekit.example.org",
	"http://livekit.example.org",
	"https://",
	"",
];

thread_local! {
	static CAPTURE: RefCell<Option<Arc<Mutex<Vec<u8>>>>> = const { RefCell::new(None) };
}

struct ThreadLocalWriter;

impl Write for ThreadLocalWriter {
	fn write(&mut self, buf: &[u8]) -> IoResult<usize> {
		CAPTURE.with_borrow(|sink| {
			if let Some(sink) = sink {
				sink.lock()
					.expect("buffer lock poisoned")
					.extend_from_slice(buf);
			}
		});

		Ok(buf.len())
	}

	fn flush(&mut self) -> IoResult<()> { Ok(()) }
}

impl<'a> MakeWriter<'a> for ThreadLocalWriter {
	type Writer = Self;

	fn make_writer(&'a self) -> Self::Writer { Self }
}

#[test]
fn smtp_display_redacts_userinfo() {
	for (value, expected) in [
		(
			Some("smtps://user:secret@mail.example.com:465"),
			"Some(\"smtps://***********@mail.example.com:465\")",
		),
		(
			Some("smtp://bot%40example.com:p%40ss@mail.example.com:587"),
			"Some(\"smtp://***********@mail.example.com:587\")",
		),
		(Some("smtp://mail.example.com:25"), "Some(\"smtp://mail.example.com:25\")"),
		(Some("smtps://user:secret@[::1]:465"), "Some(\"smtps://***********@[::1]:465\")"),
		(Some("smtps://user:secret@[invalid"), "***********"),
		(Some("smtp:user:secret"), "***********"),
		(None, "None"),
	] {
		let smtp = SmtpConfig {
			connection_uri: value.map(str::to_owned),
			..SmtpConfig::default()
		};

		let rendered = smtp.to_string();
		let row = rendered
			.lines()
			.find(|line| line.contains("connection_uri"))
			.expect("SMTP URI row present");

		assert_eq!(row, format!("| connection_uri | {expected} |"));
		assert_eq!(smtp.connection_uri.as_deref(), value);
	}
}

/// A password over bare `smtp://` is warned, whatever host the relay has.
///
/// STARTTLS, implicit TLS and a URL with no password stay quiet, and the
/// warning never repeats the password.
#[test]
fn smtp_password_over_bare_smtp_is_warned() {
	const SECRET: &str = "smtp-secret-sentinel";

	let relay =
		|scheme: &str, tail: &str| format!("{scheme}://bot%40example.com:{SECRET}@{tail}");

	for (uri, warned) in [
		(relay("smtp", "mail.example.com:587"), true),
		(relay("smtp", "mail.example.com"), true),
		(relay("smtp", "mail.example.com:587?tls=required"), false),
		(relay("smtp", "mail.example.com:587?tls=opportunistic"), false),
		(relay("smtps", "mail.example.com:465"), false),
		(relay("smtp", "127.0.0.1:25"), true),
		(relay("smtp", "localhost:25"), true),
		(relay("smtp", "[::1]:25"), true),
		("smtp://mail.example.com:25".to_owned(), false),
	] {
		let toml = format!(
			"[global.well_known]\nclient = \"https://matrix.example.com\"\n\
			 [global.smtp]\nconnection_uri = \"{uri}\"\n"
		);

		let (result, logs) = check_toml(&toml);

		result.expect("a warning rather than a refusal");
		assert_eq!(logs.contains("tls=required"), warned, "{uri}: {logs}");
		assert!(!logs.contains(SECRET), "{uri} leaked the password: {logs}");
	}
}

/// A reload may not add, change or remove the SMTP relay, nor change its sender.
///
/// The mail transport is built once at startup. The section's other settings
/// are read live, so they reload, and the refusal never repeats the password.
#[test]
fn smtp_relay_change_needs_a_restart() {
	const SECRET: &str = "smtp-secret-sentinel";

	let config = |smtp: &str| {
		let well_known = "[global.well_known]\nclient = \"https://matrix.example.com\"\n";
		let toml = format!("{well_known}[global.smtp]\n{smtp}");

		config_from_toml(&toml).expect("the config should parse")
	};

	let relay = |host: &str, sender: &str| {
		format!(
			"connection_uri = \"smtps://user:{SECRET}@{host}\"\nsender = \
			 \"{sender}@example.com\"\n"
		)
	};

	let none = config("");
	let relayed = config(&relay("mail.example.com", "noreply"));
	let moved = config(&relay("other.example.com", "noreply"));
	let renamed = config(&relay("mail.example.com", "matrix"));
	let filtered = config(&format!(
		"{}forbidden_email_domains = [\"^example[.]org$\"]\nrequire_email_for_registration = \
		 true\n",
		relay("mail.example.com", "noreply")
	));

	for (row, old, new, valid) in [
		("added", &none, &relayed, false),
		("removed", &relayed, &none, false),
		("another relay", &relayed, &moved, false),
		("another sender", &relayed, &renamed, false),
		("unchanged", &relayed, &relayed, true),
		("never set", &none, &none, true),
		("live settings", &relayed, &filtered, true),
	] {
		let result = reload(old, new);

		if let Err(error) = &result {
			assert!(!error.to_string().contains(SECRET), "{row} leaked the password");
		}

		assert_verdict(row, result, valid, "smtp");
	}
}

fn config_from_toml(toml: &str) -> Result<Config> {
	Config::new(&Figment::new().merge(Config::normalize(Data::nested(Toml::string(toml)))?))
}

fn assert_group_coverage<'a, Sections>(sections: Sections)
where
	Sections: Iterator<Item = &'a str>,
{
	let registered = schema()
		.iter()
		.filter(|section| section.group)
		.map(|section| section.section)
		.sorted_unstable();

	assert!(registered.eq(sections.sorted_unstable()));
}

fn check_with_captured_logs(config: &Config) -> (Result, String) {
	static INIT: Once = Once::new();

	// Installed once, process-wide for the whole test binary, since a per-test
	// set_default races tracing's interest cache; future capture tests reuse this.
	INIT.call_once(|| {
		let subscriber = fmt()
			.with_ansi(false)
			.with_max_level(LevelFilter::INFO)
			.with_writer(ThreadLocalWriter)
			.finish();

		set_global_default(subscriber).ok();
	});

	let captured = Arc::new(Mutex::new(Vec::new()));
	CAPTURE.with_borrow_mut(|sink| *sink = Some(Arc::clone(&captured)));

	let result = check(config);
	CAPTURE.with_borrow_mut(|sink| *sink = None);

	let logs = String::from_utf8(
		captured
			.lock()
			.expect("buffer lock poisoned")
			.clone(),
	)
	.expect("captured tracing output should be valid UTF-8");

	(result, logs)
}

#[test]
fn admin_escape_commands_default_to_off() {
	let config = default_config();

	assert!(!config.admin.escape_commands);
}

fn default_config() -> Config {
	config_from_toml("[global]\n").expect("default config should parse")
}

#[test]
fn policy_servers_default_to_the_specified_behaviour() {
	let empty = config_from_toml("[global]\n[global.rooms.policy_server]\n")
		.expect("an empty policy server section should parse");

	let sections = [
		default_config().rooms.policy_server,
		empty.rooms.policy_server,
		PolicyServer::default(),
	];

	for section in sections {
		assert!(section.enable, "{section:?}");
		assert!(section.advisory_room_versions, "{section:?}");
		assert!(!section.fail_open, "{section:?}");
		assert_eq!(section.request_timeout, 30, "{section:?}");
	}
}

#[test]
fn unix_socket_permissions_preserve_octal_digits_and_reject_invalid_digits() {
	for (digits, expected) in [
		(0, Some(0)),
		(660, Some(0o660)),
		(4_000_000_000, Some(0o4_000_000_000)),
		(888, None),
		(u32::MAX, None),
	] {
		let document = format!("[global.http.listen]\nunix_socket_perms = {digits}\n");
		let config =
			config_from_toml(&document).expect("permission digits parse as configuration");

		let result = config.get_unix_socket_perms();

		match expected {
			| Some(expected) =>
				assert_eq!(result.expect("valid octal digits convert"), expected, "{digits}"),
			| None => {
				let error = result.expect_err("invalid octal digits must fail");

				assert!(
					error
						.to_string()
						.contains("http.listen.unix_socket_perms"),
					"{error}"
				);
			},
		}
	}
}

#[test]
fn media_upload_min_free_space_defaults_to_one_gib_and_takes_either_form() {
	let default = default_config();
	let integer = config_from_toml("[global]\nmedia_upload_min_free_space = 10737418240\n")
		.expect("an integer byte count should parse");

	let suffixed = config_from_toml("[global]\nmedia_upload_min_free_space = \"10 GiB\"\n")
		.expect("a size with a suffix should parse");

	assert_eq!(default.media.upload_min_free_space, 1_073_741_824);
	assert_eq!(integer.media.upload_min_free_space, 10_737_418_240);
	assert_eq!(suffixed.media.upload_min_free_space, 10_737_418_240);
}

#[test]
fn url_preview_accept_language_defaults_to_none() {
	let config = default_config();

	assert!(config.media.url_preview.accept_language.is_none());
}

#[test]
fn state_capacity_defaults_alike_with_or_without_its_table() {
	let absent = default_config();
	let present = config_from_toml("[global.cache]\ncapacity_modifier = 1.0\n")
		.expect("a cache section without the key should parse");

	assert_eq!(absent.cache.state_capacity, present.cache.state_capacity);
	assert!(absent.cache.state_capacity > 0);
}

#[test]
fn shared_room_profile_requests_require_profile_authentication() {
	let unauthenticated = "[global]
limit_profile_requests_to_users_who_share_rooms = true
";

	let authenticated = "[global]
require_auth_for_profile_requests = true
limit_profile_requests_to_users_who_share_rooms = true
";

	for (toml, valid) in [(unauthenticated, false), (authenticated, true)] {
		let config = config_from_toml(toml).expect("the config should parse");
		let result = check(&config);

		assert_eq!(result.is_ok(), valid, "{toml}: {result:?}");
	}
}

#[test]
fn login_rate_limits_default_every_option_left_unset() {
	let rates = "[global.rate_limiting.login.failed]
per_second = 1.5

[global.rate_limiting.login.account]
per_second = 2.5

[global.rate_limiting.login.address]
per_second = 3.5
";

	let bursts = "[global.rate_limiting.login.failed]
burst_count = 7

[global.rate_limiting.login.account]
burst_count = 9

[global.rate_limiting.login.address]
burst_count = 11
";

	let account = "[global.rate_limiting.login.account]
burst_count = 9
";

	let address = "[global.rate_limiting.login.address]
per_second = 4.5
";

	for (toml, expected) in [
		("[global]\n", [(0.17, 3), (0.003, 5), (1.0, 20)]),
		(rates, [(1.5, 3), (2.5, 5), (3.5, 20)]),
		(bursts, [(0.17, 7), (0.003, 9), (1.0, 11)]),
		(account, [(0.17, 3), (0.003, 9), (1.0, 20)]),
		(address, [(0.17, 3), (0.003, 5), (4.5, 20)]),
	] {
		let config = config_from_toml(toml).expect("the config should parse");

		assert_eq!(login_limits(&config), expected, "{toml}");
	}
}

fn login_limits(config: &Config) -> [(f64, u32); 3] {
	let LoginRateLimits { failed, account, address } = &config.rate_limiting.login;

	[
		(failed.per_second, failed.burst_count),
		(account.per_second, account.burst_count),
		(address.per_second, address.burst_count),
	]
}

#[test]
fn url_preview_accept_language_can_be_reloaded_and_removed() {
	let original = default_config();
	let english = config_from_toml(
		r#"[global]
url_preview_accept_language = "en-US,en;q=0.9"
"#,
	)
	.expect("language preference should parse");

	let german = with_preview_language(&english, "de-DE,de;q=0.9,en;q=0.5");
	let language = english
		.media
		.url_preview
		.accept_language
		.as_deref();

	assert_eq!(language, Some("en-US,en;q=0.9"));

	reload(&original, &english).expect("setting a language should reload");
	reload(&english, &german).expect("changing the language should reload");
	reload(&german, &original).expect("removing the language should reload");
}

fn with_preview_language(base: &Config, language: &str) -> Config {
	let url_preview = UrlPreview {
		accept_language: Some(language.to_owned()),
		..base.media.url_preview.clone()
	};

	let media = Media { url_preview, ..base.media.clone() };

	Config { media, ..base.clone() }
}

#[test]
fn url_preview_accept_language_rejects_invalid_headers() {
	let original = default_config();

	for value in ["en\r\nX-Injected: true", "en\n", "en\0"] {
		let config = with_preview_language(&original, value);

		let error = check(&config).expect_err("invalid header must fail at startup");

		assert!(
			error
				.to_string()
				.contains("media.url_preview.accept_language"),
			"{error}"
		);

		reload(&original, &config).expect_err("invalid header must fail on reload");
	}
}

#[test]
fn ip_source_absent_parses_as_none() {
	let config = default_config();

	assert_eq!(config.http.ip_source, None);
}

#[test]
fn legacy_state_local_switch_is_recognized_and_warned() {
	let default = default_config();
	let disabled = config_from_toml(
		"[global]
resolve_state_locally = true
resolve_state_locally_shadow = true
",
	)
	.unwrap();

	assert!(!default.federation.resolve_state_locally_shadow);
	assert!(disabled.federation.resolve_state_locally_shadow);

	let (result, logs) = check_with_captured_logs(&disabled);

	result.expect("legacy state-local switch should pass config check");
	assert!(logs.contains("use federation.resolve_state_locally=false"));
}

#[test]
fn literal_pattern_is_warned_with_the_escaped_form() {
	let config = config_from_toml(
		"[global]
dns_passthru_domains = [\"example.com\"]
",
	)
	.unwrap();

	let (result, logs) = check_with_captured_logs(&config);

	result.expect("a literal pattern should warn rather than refuse the config");
	assert!(logs.contains("network.dns.passthru_domains"));
	// A raw string: the rendered suggestion carries the doubled backslash a TOML
	// basic string needs, so this is the text an operator can paste.
	assert!(
		logs.contains(r#""example\\.com""#),
		"the warning offers the escaped form: {logs}"
	);
}

// Two of the options match localparts, so the check must cover them without the
// wording claiming they are hosts.
#[test]
fn a_localpart_option_is_covered_too() {
	let config = config_from_toml(
		"[global]
forbidden_usernames = [\"bad_user.name\"]
",
	)
	.unwrap();

	let (result, logs) = check_with_captured_logs(&config);

	result.expect("a literal pattern should warn rather than refuse the config");
	assert!(logs.contains("registration.forbidden_usernames"));
	assert!(!logs.contains("host name"), "localparts are not host names: {logs}");
}

#[test]
fn turn_provider_conflicts_refuse_the_config() {
	let both = concat!(
		"[global.turn.endpoint]\n",
		"url = \"http://127.0.0.1:8088/\"\n",
		"[global.turn.cloudflare]\n",
		"key_id = \"0123456789abcdef\"\n",
		"token = \"secret\"\n",
	);

	let no_lifetime = concat!(
		"[global.turn]\n",
		"ttl = 0\n",
		"[global.turn.endpoint]\n",
		"url = \"http://127.0.0.1:8088/\"\n",
	);

	assert_refused(both, "turn.cloudflare.key_id");
	assert_refused(no_lifetime, "turn.ttl");
}

fn assert_refused(toml: &str, field: &str) {
	let (result, _) = check_toml(toml);
	let error = result
		.expect_err("the config is refused")
		.to_string();

	assert!(error.contains(field), "{error}");
}

#[test]
fn turn_provider_warnings_name_what_is_wrong() {
	let tokenless = concat!("[global.turn.cloudflare]\n", "key_id = \"0123456789abcdef\"\n");
	let overridden = concat!(
		"[global.turn]\n",
		"uris = [\"turn:turn.example.com\"]\n",
		"secret = \"secret\"\n",
		"[global.turn.endpoint]\n",
		"url = \"http://127.0.0.1:8088/\"\n",
	);

	assert_warns(tokenless, "turn.cloudflare.token");
	assert_warns(overridden, "are ignored");
}

fn assert_warns(toml: &str, needle: &str) {
	let (result, logs) = check_toml(toml);

	result.expect("a warning rather than a refusal");
	assert!(logs.contains(needle), "{logs}");
}

#[test]
fn an_emergency_password_that_is_no_password_is_refused() {
	for value in ["", "*"] {
		let toml = format!("[global.authentication]\nemergency_password = \"{value}\"\n");

		assert_refused(&toml, "authentication.emergency_password");
	}

	let toml = "[global.authentication]\nemergency_password = \"**\"\n";
	let config = config_from_toml(toml).expect("the config should parse");

	check(&config).expect("any other password should pass");
}

/// A configured token outside the specification's grammar works.
///
/// The warning names its setting and never the token, which is a secret.
#[test]
fn a_registration_token_outside_the_grammar_is_warned() {
	const WARNING: &str = "some clients may not accept";

	let path = temp_dir().join(format!("tuwunel-registration-token-grammar.{}", id()));
	let long = "a".repeat(65);
	let toml = format!("[global.registration]\ntoken_file = '{}'\n", path.display());

	for (token, warned) in [("a.b_c~d-9", false), ("hunter&2", true), (&long, true)] {
		let inline = format!("[global.registration]\ntoken = '{token}'\n");
		let (result, logs) = check_toml(&inline);

		result.expect("any token but an empty one passes");
		assert_eq!(logs.contains(WARNING), warned, "{token}: {logs}");
		assert_eq!(logs.contains("`registration.token`"), warned, "{token}: {logs}");
		assert!(!logs.contains(token), "{logs}");

		write(&path, format!("fine {token}\n")).expect("token file written");

		let (result, logs) = check_toml(&toml);

		result.expect("a token file with any text passes");
		assert_eq!(logs.contains("holds tokens that work"), warned, "{token}: {logs}");
		assert!(!warned || logs.contains("irregular=1"), "{token}: {logs}");
		assert!(!logs.contains(token), "{logs}");
	}

	remove_file(&path).expect("token file removed");
}

#[test]
fn a_blank_registration_token_file_is_warned() {
	let path = temp_dir().join(format!("tuwunel-registration-token-file.{}", id()));
	let toml = format!("[global.registration]\ntoken_file = '{}'\n", path.display());

	for (text, warned) in [("\n", true), (" \t\r\n", true), ("token\n", false)] {
		write(&path, text).expect("token file written");

		let (result, logs) = check_toml(&toml);

		result.expect("a token file with any text passes");
		assert_eq!(logs.contains("holds only whitespace"), warned, "{text:?}: {logs}");
	}

	write(&path, "").expect("token file written");
	assert_refused(&toml, "registration.token_file");
	remove_file(&path).expect("token file removed");
}

// A pattern of bare dots is the any-character idiom, not a name typed by mistake.
#[test]
fn an_any_character_pattern_is_left_alone() {
	let config = config_from_toml(
		"[global]
dns_passthru_domains = [\".\", \"..\"]
",
	)
	.unwrap();

	let (result, logs) = check_with_captured_logs(&config);

	result.expect("an any-character pattern should pass the config check");
	assert!(
		!logs.contains("which is a regular expression"),
		"bare dots must not warn: {logs}"
	);
}

#[test]
fn deliberate_patterns_are_left_alone() {
	let config = config_from_toml(
		"[global]
dns_passthru_domains = [\"^example\\\\.com$\", \".*\\\\.example\\\\.com\", \"localhost\"]
",
	)
	.unwrap();

	let (result, logs) = check_with_captured_logs(&config);

	result.expect("deliberate patterns should pass the config check");
	assert!(
		!logs.contains("which is a regular expression"),
		"escaped, anchored and dotless patterns must not warn: {logs}"
	);
}

#[test]
fn unrelated_unknown_key_remains_strictly_rejected() {
	let config = config_from_toml(
		"[global]
error_on_unknown_config_opts = true
resolve_state_locally_shadow = false
unrelated_unknown_key = true
",
	)
	.unwrap();

	let (result, _) = check_with_captured_logs(&config);

	assert!(result.is_err(), "strict checking accepted an unrelated unknown key");
}

#[test]
fn every_deprecated_key_is_named() {
	let (result, logs) = check_toml(
		"[global]
appservice_keys_claims = true
cache_capacity = 1
max_concurrent_requests = 1
",
	);

	assert!(result.is_ok(), "deprecated keys refuse no start: {result:?}");

	for warning in [
		"\"appservice_keys_claims\" is deprecated",
		"\"cache_capacity\" is deprecated",
		"\"max_concurrent_requests\" is deprecated",
	] {
		assert!(logs.contains(warning), "each key is named, {warning} too: {logs}");
	}
}

#[test]
fn legacy_state_local_switch_is_reloadable() {
	let enabled = config_from_toml(
		"[global]\nresolve_state_locally = true\nresolve_state_locally_shadow = false\n",
	)
	.unwrap();

	let disabled = config_from_toml(
		"[global]\nresolve_state_locally = true\nresolve_state_locally_shadow = true\n",
	)
	.unwrap();

	reload(&enabled, &disabled).expect("legacy state-local switch should reload");
}

#[test]
fn prev_events_concurrency_is_nonzero_and_reloadable() {
	let default = default_config();
	let zero = config_from_toml("[global]\nprev_events_concurrency = 0\n").unwrap();
	let one = config_from_toml("[global]\nprev_events_concurrency = 1\n").unwrap();

	assert_eq!(
		default.federation.history.prev_events_concurrency,
		u16::try_from(MAX_PREV_EVENTS).unwrap()
	);

	assert!(check(&default).is_ok(), "default concurrency should pass validation");
	assert!(check(&zero).is_err(), "zero concurrency should fail validation");
	assert!(check(&one).is_ok(), "one recovery slot should pass validation");
	reload(&default, &one).expect("previous-event concurrency should reload");
}

#[cfg(feature = "jwt_login")]
#[test]
fn jwt_expiry_needs_a_nonzero_access_token_ttl() {
	let config = |enable: bool, expire: bool, ttl: u64| {
		let toml = format!(
			"[global.jwt]\nenable = {enable}\nkey = \"secret\"\nexpire_access_token = \
			 {expire}\n[global.authentication]\naccess_token_ttl = {ttl}\n"
		);

		config_from_toml(&toml).unwrap()
	};

	assert!(check(&config(true, true, 1)).is_ok(), "a lasting token should pass validation");

	let dead = check(&config(true, true, 0))
		.expect_err("a dead token should fail validation")
		.to_string();

	assert!(dead.contains("'jwt.expire_access_token' directive"), "{dead}");
	assert!(check(&config(true, false, 0)).is_ok(), "no expiry should pass validation");
	assert!(check(&config(false, true, 0)).is_ok(), "no JWT login should pass validation");
	reload(&default_config(), &config(true, true, 1)).expect("JWT expiry should reload");
}

#[test]
fn malformed_legacy_state_local_switch_is_rejected() {
	let result = config_from_toml(
		r#"[global]
		resolve_state_locally_shadow = "false"
"#,
	);

	let Err(error) = result else {
		panic!("a string parsed as the legacy boolean switch");
	};

	assert!(
		error
			.to_string()
			.contains("resolve_state_locally_shadow")
	);
}

#[test]
fn ip_source_connect_info_parses() {
	let config = config_from_toml(
		r#"[global]
ip_source = "connect_info"
"#,
	)
	.unwrap();

	assert_eq!(config.http.ip_source, Some(IpSource::ConnectInfo));
}

#[test]
fn ip_source_rightmost_x_forwarded_for_parses() {
	let config = config_from_toml(
		r#"[global]
ip_source = "rightmost_x_forwarded_for"
"#,
	)
	.unwrap();

	assert_eq!(config.http.ip_source, Some(IpSource::RightmostXForwardedFor));
}

#[test]
fn ip_source_cf_connecting_ip_parses() {
	let config = config_from_toml(
		r#"[global]
ip_source = "cf_connecting_ip"
"#,
	)
	.unwrap();

	assert_eq!(config.http.ip_source, Some(IpSource::CfConnectingIp));
}

#[test]
fn ip_source_issue_427_values_parse() {
	for (value, expected) in [
		("connect_info", IpSource::ConnectInfo),
		("rightmost_x_forwarded_for", IpSource::RightmostXForwardedFor),
		("rightmost_forwarded", IpSource::RightmostForwarded),
		("x_real_ip", IpSource::XRealIp),
		("cf_connecting_ip", IpSource::CfConnectingIp),
		("true_client_ip", IpSource::TrueClientIp),
		("fly_client_ip", IpSource::FlyClientIp),
		("cloudfront_viewer_address", IpSource::CloudFrontViewerAddress),
	] {
		let config = config_from_toml(&format!(
			r#"[global]
ip_source = "{value}"
"#,
		))
		.unwrap();

		assert_eq!(config.http.ip_source, Some(expected), "{value}");
	}
}

#[test]
fn ip_source_camel_case_and_bogus_fail_to_parse() {
	for value in ["CamelCase", "bogus"] {
		let result = config_from_toml(&format!(
			r#"[global]
ip_source = "{value}"
"#,
		));

		let Err(err) = result else {
			panic!("ip_source value {value:?} should fail to parse");
		};

		let err = err.to_string();
		assert!(err.contains("ip_source"), "{err}");
		assert!(err.contains("global.ip_source"), "{err}");
		assert!(err.contains(value), "{err}");
	}
}

#[test]
fn check_accepts_absent_connect_info_and_cf_connecting_ip() {
	let absent = default_config();
	let connect_info = config_from_toml(
		r#"[global]
ip_source = "connect_info"
"#,
	)
	.unwrap();
	let cf_connecting_ip = config_from_toml(
		r#"[global]
ip_source = "cf_connecting_ip"
"#,
	)
	.unwrap();

	let (result, logs) = check_with_captured_logs(&absent);
	result.expect("absent ip_source should pass config check");
	assert!(!logs.contains("http.ip_source selects a header-based source"));

	let (result, logs) = check_with_captured_logs(&connect_info);
	result.expect("connect_info should pass config check");
	assert!(!logs.contains("http.ip_source selects a header-based source"));

	let (result, logs) = check_with_captured_logs(&cf_connecting_ip);
	result.expect("cf_connecting_ip should pass config check");
	assert!(logs.contains("http.ip_source selects a header-based source"));
	assert!(logs.contains("source=CfConnectingIp"));
}

#[test]
fn only_a_loopback_socket_peer_identifies_no_client() {
	let cases = [
		(IpSource::ConnectInfo, "127.0.0.1", false),
		(IpSource::ConnectInfo, "127.0.0.2", false),
		(IpSource::ConnectInfo, "::1", false),
		(IpSource::ConnectInfo, "::ffff:127.0.0.1", false),
		(IpSource::ConnectInfo, "192.0.2.1", true),
		(IpSource::ConnectInfo, "2001:db8::1", true),
		(IpSource::RightmostXForwardedFor, "127.0.0.1", true),
		(IpSource::XRealIp, "192.0.2.1", true),
	];

	for (source, client, expected) in cases {
		let identified = source.identifies_client(address(client));

		assert_eq!(identified, expected, "{source:?} {client}");
	}

	assert!(
		!IpSource::ConnectInfo.identifies_client(UNIX_SOCKET_PEER.ip()),
		"the Unix listener's peer must identify no single client"
	);
}

fn address(text: &str) -> IpAddr { text.parse().expect("test address parses") }

#[test]
fn address_keys_group_ipv6_prefixes_and_mapped_ipv4() {
	assert_eq!(
		address_key(address("2001:db8:1:2::1")),
		address_key(address("2001:db8:1:2:ffff:ffff:ffff:ffff")),
		"rotating the host half must not grant another budget"
	);

	assert_ne!(
		address_key(address("2001:db8:1:2::1")),
		address_key(address("2001:db8:1:3::1")),
		"distinct IPv6 prefixes retain independent budgets"
	);

	assert_eq!(address_key(address("::ffff:192.0.2.1")), address_key(address("192.0.2.1")));
}

#[test]
fn a_client_limit_skips_a_shared_address_and_groups_a_prefix() {
	let limited = |source: IpSource, clients: [&str; 2]| {
		let buckets = TokenBuckets::<IpAddr>::default();
		let one = Limit { rate: 0.001, burst: 1 };

		clients
			.map(|client| source.check_client(&buckets, address(client), one, "Refused."))
			.map(|outcome| outcome.is_err())
	};

	let peer = IpSource::ConnectInfo;

	assert_eq!(limited(peer, ["127.0.0.1", "127.0.0.1"]), [false, false], "shared peer");
	assert_eq!(limited(IpSource::XRealIp, ["127.0.0.1", "127.0.0.1"]), [false, true]);
	assert_eq!(limited(peer, ["2001:db8:1:2::1", "2001:db8:1:2::2"]), [false, true], "one /64");
	assert_eq!(limited(peer, ["2001:db8:1:2::1", "2001:db8:1:3::1"]), [false, false]);
}

#[test]
fn check_warns_when_local_listeners_have_no_forwarding_header() {
	const WARNING: &str = "listener are not limited per client address";

	let unix = "[global]\nunix_socket_path = \"/run/tuwunel.sock\"\n";
	let cases = [
		("default loopback listeners", "[global]\n".to_owned(), true),
		("unix socket", unix.to_owned(), true),
		(
			"unix socket with connect_info",
			format!("{unix}ip_source = \"connect_info\"\n"),
			true,
		),
		(
			"unix socket with a header source",
			format!("{unix}ip_source = \"rightmost_x_forwarded_for\"\n"),
			false,
		),
		("public listener", "[global]\naddress = \"0.0.0.0\"\n".to_owned(), false),
	];

	for (name, toml, warns) in cases {
		let (result, logs) = check_toml(&toml);

		result.expect("listener config should pass config check");
		assert_eq!(logs.contains(WARNING), warns, "{name}");
	}
}

fn check_toml(toml: &str) -> (Result, String) {
	let config = config_from_toml(toml).expect("test config should parse");

	check_with_captured_logs(&config)
}

#[test]
fn check_warns_when_mas_provisioning_provider_is_untrusted() {
	let untrusted_provisioning = r#"[global]
mas_secret = "provisioning-secret"

[[global.identity_provider]]
brand = "MAS"
client_id = "mas"
client_secret = "oauth-secret"
"#;

	let trusted_provisioning = r#"[global]
mas_secret = "provisioning-secret"

[[global.identity_provider]]
brand = "MAS"
client_id = "mas"
client_secret = "oauth-secret"
trusted = true
"#;

	let untrusted_login = r#"[global]

[[global.identity_provider]]
brand = "MAS"
client_id = "mas"
client_secret = "oauth-secret"
"#;

	let cases = [
		("untrusted provisioning provider", untrusted_provisioning, true),
		("trusted provisioning provider", trusted_provisioning, false),
		("untrusted login-only provider", untrusted_login, false),
	];

	for (name, toml, warns) in cases {
		let (result, logs) = check_toml(toml);

		result.expect("MAS provider config should pass config check");
		assert_eq!(logs.contains("configured without `trusted = true`"), warns, "{name}");
	}
}

#[test]
fn check_warns_when_oidc_registration_token_is_set() {
	let token_unset = "[global]\n";

	let token_empty = r#"[global]
oidc_registration_access_token = ""
"#;

	let token_set = r#"[global]
oidc_registration_access_token = "initial-access-token"
"#;

	let cases = [
		("token unset", token_unset, false),
		("token empty", token_empty, false),
		("token set", token_set, true),
	];

	for (name, toml, warns) in cases {
		let config = config_from_toml(toml).expect("OIDC registration config should parse");
		let (result, logs) = check_with_captured_logs(&config);
		let secret = config
			.authentication
			.oidc
			.registration_access_token
			.as_str();

		result.expect("OIDC registration config should pass config check");
		assert_eq!(
			logs.contains("authentication.oidc.registration_access_token is set"),
			warns,
			"{name}"
		);

		assert!(secret.is_empty() || !logs.contains(secret), "{name} leaked the token value");
	}
}

#[test]
fn check_warns_about_url_preview_allowlist_entries() {
	let cases = [
		("a host entry", r#"domain_contains_allowlist = ["youtube.com"]"#, None),
		(
			"a URL entry",
			r#"domain_contains_allowlist = ["https://youtube.com"]"#,
			Some("host alone"),
		),
		(
			"an empty domain entry",
			r#"domain_contains_allowlist = [""]"#,
			Some("matches nothing"),
		),
		("an empty URL entry", r#"url_contains_allowlist = [""]"#, None),
		(
			"a wildcard entry",
			r#"domain_contains_allowlist = ["*"]"#,
			Some("All URLs are allowed"),
		),
	];

	for (name, setting, warning) in cases {
		let config =
			config_from_toml(&format!("[global.media.url_preview]\n{setting}\n")).unwrap();

		let (result, logs) = check_with_captured_logs(&config);

		result.expect("a preview allowlist should pass config check");
		let warned = ["never matches", "matches nothing", "All URLs are allowed"]
			.iter()
			.any(|marker| logs.contains(marker));

		assert_eq!(warned, warning.is_some(), "{name}");

		assert!(warning.is_none_or(|warning| logs.contains(warning)), "{name}");
	}
}

#[test]
fn check_bounds_the_animated_thumbnail_concurrency() {
	let cases = [
		("the default", "[global]\n", true),
		("zero", "[global]\nmedia_thumbnail_animated_concurrency = 0\n", false),
		("the ceiling", "[global]\nmedia_thumbnail_animated_concurrency = 1024\n", true),
		("past it", "[global]\nmedia_thumbnail_animated_concurrency = 1025\n", false),
	];

	for (name, toml, accepted) in cases {
		let config = config_from_toml(toml).unwrap();

		assert_eq!(check(&config).is_ok(), accepted, "{name}");
	}
}

#[test]
fn profile_count_limits_are_positive_and_reloadable() {
	let default = default_config();

	assert_eq!(default.profile.max_remote_fields, 100);
	assert_eq!(default.profile.max_fields_per_request, 64);

	let changed = config_from_toml(
		"[global]
max_remote_profile_fields = 2
max_profile_fields_per_request = 3
",
	)
	.unwrap();

	check(&changed).expect("positive overrides should load");
	reload(&default, &changed).expect("positive overrides should reload");

	for (name, path) in [
		("max_remote_profile_fields", "profile.max_remote_fields"),
		("max_profile_fields_per_request", "profile.max_fields_per_request"),
	] {
		let config = config_from_toml(&format!("[global]\n{name} = 0\n")).unwrap();
		let error = check(&config).expect_err("zero must not disable a count limit");

		assert!(error.to_string().contains(path));
		assert!(reload(&default, &config).is_err());
	}
}

#[test]
fn thread_latest_reply_search_limit_is_positive_and_reloadable() {
	let default = default_config();

	let limit = default
		.rooms
		.redaction
		.thread_latest_reply_search_limit;

	assert_eq!(limit, 1024);

	let changed = config_from_toml("[global]\nthread_latest_reply_search_limit = 3\n").unwrap();

	check(&changed).expect("a positive search limit should load");
	reload(&default, &changed).expect("a positive search limit should reload");

	let zero = config_from_toml("[global]\nthread_latest_reply_search_limit = 0\n").unwrap();
	let error = check(&zero).expect_err("zero must not disable the search limit");

	assert!(
		error
			.to_string()
			.contains("rooms.redaction.thread_latest_reply_search_limit")
	);

	assert!(reload(&default, &zero).is_err());
}

#[test]
fn thread_summary_search_limit_is_positive_and_reloadable() {
	let default = default_config();

	let limit = default
		.rooms
		.relations
		.thread_summary_search_limit;

	assert_eq!(limit, 1024);

	let empty = config_from_toml("[global.rooms.relations]\n").unwrap();

	assert_eq!(empty.rooms.relations.thread_summary_search_limit, 1024);

	let changed =
		config_from_toml("[global.rooms.relations]\nthread_summary_search_limit = 3\n").unwrap();

	assert_eq!(
		changed
			.rooms
			.relations
			.thread_summary_search_limit,
		3
	);

	check(&changed).expect("a positive search limit should load");
	reload(&default, &changed).expect("a positive search limit should reload");

	let zero =
		config_from_toml("[global.rooms.relations]\nthread_summary_search_limit = 0\n").unwrap();

	let error = check(&zero).expect_err("zero must not disable the search limit");

	assert!(
		error
			.to_string()
			.contains("rooms.relations.thread_summary_search_limit")
	);

	assert!(reload(&default, &zero).is_err());
}

#[test]
fn bundle_search_limits_default_and_reload() {
	let limits = |config: &Config| {
		let relations = config.rooms.relations;

		(relations.edit_search_limit, relations.reference_search_limit)
	};

	let default = default_config();
	let empty = config_from_toml("[global.rooms.relations]\n").unwrap();

	assert_eq!(limits(&default), (1024, 1024));
	assert_eq!(limits(&empty), (1024, 1024));

	for expected in [(3, 5), (0, 0)] {
		let (edits, references) = expected;
		let toml = format!(
			"[global.rooms.relations]\nedit_search_limit = {edits}\nreference_search_limit = \
			 {references}\n"
		);

		let changed = config_from_toml(&toml).unwrap();

		assert_eq!(limits(&changed), expected);
		check(&changed).expect("the search limits should load");
		reload(&default, &changed).expect("the search limits should reload");
	}
}

#[test]
fn inverted_bounds_are_refused_at_startup_and_reload() {
	let default = default_config();
	let hierarchy = |min: u64, max: u64| {
		format!("[global.cache.space_hierarchy]\nttl_min = {min}\nttl_max = {max}\n")
	};

	let typing = |min: u64, max: u64| {
		format!("[global.typing]\nclient_timeout_min_s = {min}\nclient_timeout_max_s = {max}\n")
	};

	let ttl_min = "cache.space_hierarchy.ttl_min";

	for (document, key) in [
		(hierarchy(600, 600), ttl_min),
		(hierarchy(601, 600), ttl_min),
		(typing(46, 45), "typing.client_timeout_min_s"),
	] {
		let config = config_from_toml(&document).unwrap();
		let error = check(&config).expect_err("an inverted pair must not load");

		assert!(error.to_string().contains(key), "{document}");
		assert!(reload(&default, &config).is_err(), "{document}");
	}

	for document in [hierarchy(599, 600), typing(45, 45)] {
		let config = config_from_toml(&document).unwrap();

		check(&config).expect("an ordered pair should load");
		reload(&default, &config).expect("an ordered pair should reload");
	}
}

#[test]
fn a_reload_that_changes_storage_providers_is_refused() {
	let default = default_config();
	let section =
		|bucket: &str| format!("[global.storage_provider.archive.s3]\nbucket = {bucket}\n");

	let added = config_from_toml(&section("\"archive\"")).unwrap();
	let changed = config_from_toml(&section("\"elsewhere\"")).unwrap();

	check(&added).expect("an unused provider section should load");
	reload(&added, &added).expect("an unchanged provider section should reload");

	for (old, new) in [(&default, &added), (&added, &changed), (&added, &default)] {
		let error = reload(old, new).expect_err("a provider change must not reload");

		assert!(error.to_string().contains("storage_provider"));
	}
}

#[test]
fn a_config_with_no_enabled_upload_provider_is_refused() {
	let disabled = "[global.storage_provider.archive.s3]\nregion = \"us-west-2\"\n";
	let media = |lists: &str| format!("[global.media]\n{lists}\n{disabled}");
	let both = r#"storage_providers = ["media", "archive"]"#;
	let fallback = config_from_toml(&media(both)).unwrap();

	check(&fallback).expect("the built-in provider should still receive uploads");

	for document in [
		media(r#"storage_providers = ["archive"]"#),
		media(&format!("{both}\nstore_on_providers = [\"archive\"]")),
	] {
		let config = config_from_toml(&document).unwrap();

		for result in [check(&config), reload(&fallback, &config)] {
			let error = result.expect_err("uploads must have a provider");

			assert!(error.to_string().contains("No enabled"), "{document}");
		}
	}

	let replaced =
		config_from_toml("[global.storage_provider.media.local]\nbase_path = \"\"\n").unwrap();

	let error = check(&replaced).expect_err("an empty built-in replacement leaves none");

	assert!(error.to_string().contains("No enabled"));
}

#[test]
fn reload_rejects_none_to_some_and_some_to_none() {
	let none = default_config();
	let some = config_from_toml(
		r#"[global]
ip_source = "connect_info"
"#,
	)
	.unwrap();
	let other_some = config_from_toml(
		r#"[global]
ip_source = "rightmost_x_forwarded_for"
"#,
	)
	.unwrap();

	assert_ip_source_reload_rejected(&none, &some);
	assert_ip_source_reload_rejected(&some, &none);
	assert_ip_source_reload_rejected(&some, &other_some);
}

fn assert_ip_source_reload_rejected(old: &Config, new: &Config) {
	let error = reload(old, new).expect_err("changing the IP source must fail");
	let message = error.to_string();

	assert!(
		message.contains("'http.ip_source'") && message.contains("cannot be changed at runtime"),
		"{error}"
	);
}

#[test]
fn s3_storage_provider_debug_masks_credentials() {
	let config = StorageProviderS3 {
		key: Some("AKIAIOSFODNN7EXAMPLE".to_owned()),
		secret: Some("wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".to_owned()),
		token: Some("session-token".to_owned()),
		kms: Some("kms-material".to_owned()),
		..Default::default()
	};

	let dump = format!("{config:?}");

	for (field, secret) in [
		("key", "AKIAIOSFODNN7EXAMPLE"),
		("secret", "wJalrXUtnFEMI"),
		("token", "session-token"),
		("kms", "kms-material"),
	] {
		assert_masked(&dump, field, secret, "Some(<redacted>)");
	}
}

fn assert_masked(dump: &str, field: &str, secret: &str, mask: &str) {
	assert!(!dump.contains(secret), "{field} leaked in Debug: {dump}");
	assert!(
		dump.contains(&format!("{field}: {mask}")),
		"{field} should appear as {mask}: {dump}"
	);
}

#[test]
fn identity_provider_debug_masks_client_secret() {
	let config = config_from_toml(
		r#"[[global.identity_provider]]
brand = "test"
client_id = "test"
client_secret = "client-secret-sentinel"
"#,
	)
	.expect("identity provider config should parse");

	let provider = config
		.identity_provider
		.values()
		.next()
		.expect("one identity provider configured");

	let dump = format!("{provider:#?}");

	assert_masked(&dump, "client_secret", "client-secret-sentinel", "Some(<redacted>)");
}

#[test]
fn jwt_config_debug_masks_key() {
	let config = JwtConfig {
		key: "jwt-key-sentinel".to_owned(),
		..Default::default()
	};

	let dump = format!("{config:#?}");

	assert_masked(&dump, "key", "jwt-key-sentinel", "<redacted>");
}

#[test]
fn appservice_debug_masks_tokens() {
	let config = AppService {
		as_token: "as-token-sentinel".to_owned(),
		hs_token: "hs-token-sentinel".to_owned(),
		..Default::default()
	};

	let dump = format!("{config:#?}");

	assert_masked(&dump, "as_token", "as-token-sentinel", "<redacted>");
	assert_masked(&dump, "hs_token", "hs-token-sentinel", "<redacted>");
}

#[test]
fn reload_accepts_unchanged_none_and_unchanged_some() {
	let none = default_config();
	let some = config_from_toml(
		r#"[global]
ip_source = "rightmost_x_forwarded_for"
"#,
	)
	.unwrap();

	reload(&none, &none).expect("unchanged none config should reload");
	reload(&some, &some).expect("unchanged some config should reload");
}

fn check_support_pgp_key(value: &str) -> Result {
	let toml = format!(
		"[global.well_known.support_contact.admin]\nrole = \"m.role.admin\"\nemail_address = \
		 \"admin@example.com\"\npgp_key = \"{value}\"\n"
	);

	check_toml(&toml).0
}

#[test]
fn pgp_key_accepts_any_uri_scheme() {
	for value in [
		"https://example.com/key.asc",
		"openpgp4fpr:8B77919975EAFA5E2456EE03665FE73077489DB0",
		"dns:HASH._openpgpkey.example.com?type=OPENPGPKEY",
	] {
		check_support_pgp_key(value)
			.unwrap_or_else(|e| panic!("`{value}` should be accepted as a pgp_key: {e}"));
	}
}

#[test]
fn pgp_key_rejects_raw_material_and_bare_fingerprints() {
	let err = check_support_pgp_key("8B77919975EAFA5E2456EE03665FE73077489DB0").unwrap_err();
	assert!(err.to_string().contains("openpgp4fpr"), "{err}");

	let err = check_support_pgp_key("-----BEGIN PGP PUBLIC KEY BLOCK-----").unwrap_err();
	assert!(err.to_string().contains("inlined key material"), "{err}");

	let err = check_support_pgp_key("openpgp4fpr:nothex").unwrap_err();
	assert!(err.to_string().contains("hex fingerprint"), "{err}");
}

#[test]
fn livekit_url_accepts_https_or_an_unset_option() {
	let unset = default_config();

	check(&unset).expect("the LiveKit URL is optional");

	for value in ["https://livekit.example.org/jwt", "Https://livekit.example.org/jwt"] {
		let toml = format!("[global.well_known]\nlivekit_url = \"{value}\"\n");
		let https = config_from_toml(&toml).expect("LiveKit URL config should parse");

		check(&https).expect("a full HTTPS URL should pass config validation");
		reload(&unset, &https).expect("a full HTTPS URL should also pass reload validation");
		reload(&https, &unset).expect("removing the LiveKit URL should pass reload validation");
	}
}

#[test]
fn livekit_url_rejects_invalid_addresses_on_startup_and_reload() {
	let unset = default_config();

	for value in INVALID_LIVEKIT_URLS {
		let toml = format!("[global.well_known]\nlivekit_url = \"{value}\"\n");
		let config = config_from_toml(&toml).expect("LiveKit URL config should parse");

		for result in [check(&config), reload(&unset, &config)] {
			let error = result
				.expect_err("an invalid LiveKit URL must be refused")
				.to_string();

			assert!(error.contains("well_known.livekit_url"), "{value:?}: {error}");
		}
	}
}

#[test]
fn rtc_transports_accept_a_livekit_entry() {
	check_rtc_transport(
		r#"{ type = "livekit", livekit_service_url = "https://lk.example.org" }"#,
	)
	.expect("a livekit transport should be accepted");
}

fn check_rtc_transport(entry: &str) -> Result { check_rtc_transports(entry).0 }

fn check_rtc_transports(entries: &str) -> (Result, String) {
	let toml = format!("[global.well_known]\nrtc_transports = [{entries}]\n");

	check_toml(&toml)
}

/// A LiveKit entry's keys that clients are never sent are warned about by
/// name, without their values, which may be secrets.
///
/// A custom type keeps every key, so none of its keys is named.
#[test]
fn rtc_transports_warn_about_keys_clients_are_not_sent() {
	const WARNING: &str = "keys that clients are never sent";

	let logs = rtc_transport_logs(
		r#"
		{ type = "org.example.sfu", server_name = "custom.example.org", region = "eu" },
		{ type = "livekit", livekit_service_uri = "https://misspelled.example.org" },
		{ type = "m.livekit", url = "wss://lk.example.org", server_name = "sfu.example.org" }
		"#,
	);

	assert_eq!(logs.matches(WARNING).count(), 2, "one warning per LiveKit entry: {logs}");
	assert!(logs.contains("keys=livekit_service_uri"), "the misspelled key: {logs}");
	assert!(logs.contains("keys=server_name"), "the key LiveKit entries lack: {logs}");

	for value in ["misspelled.example.org", "sfu.example.org", "custom.example.org"] {
		assert!(!logs.contains(value), "{value} is not logged: {logs}");
	}

	assert_documented_entries_lack(WARNING);
}

fn rtc_transport_logs(entries: &str) -> String {
	let (result, logs) = check_rtc_transports(entries);

	result.expect("the transports should be accepted");
	logs
}

/// Asserts that no `rtc_transports` entry the documentation gives draws a
/// warning.
///
/// Each is checked alone, so a failure names the entry that drew it.
#[track_caller]
fn assert_documented_entries_lack(warning: &str) {
	let entries = [
		r#"{ type = "livekit", url = "wss://lk.example.org" }"#,
		r#"{ type = "m.livekit", url = "wss://lk.example.org" }"#,
		r#"{ type = "livekit", livekit_service_url = "https://lk.example.org" }"#,
	];

	for entry in entries {
		let logs = rtc_transport_logs(entry);

		assert!(!logs.contains(warning), "{entry} is as documented: {logs}");
	}
}

/// A LiveKit entry's token service URL that is not an absolute `https://` one
/// with a host is warned about.
///
/// Both LiveKit types are checked, since each holds the URL in its own struct.
#[test]
fn rtc_transports_warn_about_a_service_url_that_is_not_https() {
	const WARNING: &str = "livekit_service_url is not an absolute https:// URL";

	let entries = |value: &str| {
		let service = format!(r#"livekit_service_url = "{value}""#);
		let legacy = format!(r#"{{ type = "livekit", {service} }}"#);
		let current =
			format!(r#"{{ type = "m.livekit", url = "wss://lk.example.org", {service} }}"#);

		[legacy, current]
	};

	for value in INVALID_LIVEKIT_URLS {
		let field = format!("livekit_service_url=\"{value}\"");

		for entry in entries(value) {
			let logs = rtc_transport_logs(&entry);

			assert!(logs.contains(WARNING), "{entry} is warned about: {logs}");
			assert!(logs.contains(&field), "{entry} is warned about by its URL: {logs}");
		}
	}

	for value in ["https://lk.example.org", "Https://lk.example.org/jwt"] {
		for entry in entries(value) {
			let logs = rtc_transport_logs(&entry);

			assert!(!logs.contains(WARNING), "{entry} is usable: {logs}");
		}
	}

	assert_documented_entries_lack(WARNING);
}

#[test]
fn rtc_transports_refuse_malformed_entries() {
	let err = check_rtc_transport(r#""livekit""#).unwrap_err();

	assert!(err.to_string().contains("not a valid object"), "{err}");

	let err =
		check_rtc_transport(r#"{ livekit_service_url = "https://lk.example.org" }"#).unwrap_err();

	assert!(
		err.to_string()
			.contains("`type` is not a valid string"),
		"{err}"
	);

	let err = check_rtc_transport(r#"{ type = "BadType" }"#).unwrap_err();

	assert!(err.to_string().contains(r#""BadType""#), "{err}");
}

#[test]
fn default_power_level_content_override_accepts_a_table() {
	let config = config_from_toml(
		"[global]
[global.default_power_level_content_override]
users_default = 50
",
	)
	.expect("a table value parses");

	check(&config)
		.expect("a table default_power_level_content_override should pass config check");
}

#[test]
fn default_power_level_content_override_rejects_a_non_table() {
	let config = config_from_toml(
		"[global]
default_power_level_content_override = false
",
	)
	.expect("a scalar value parses into config");

	let err = check(&config)
		.expect_err("a non-table default_power_level_content_override must be rejected")
		.to_string();

	assert!(err.contains("rooms.default_power_level_content_override"), "{err}");
}

#[test]
fn an_unsupported_room_version_is_refused_as_incompatible() {
	let config = default_config();

	config
		.require_supported_room_version(&RoomVersionId::V12)
		.expect("room version 12 is supported");

	let error = config
		.require_supported_room_version(&RoomVersionId::V1)
		.expect_err("room version 1 is not supported");

	let refused = IncompatibleRoomVersionErrorData::new(RoomVersionId::V1);

	assert_eq!(error.status_code(), StatusCode::BAD_REQUEST);
	assert_eq!(error.kind(), ErrorKind::IncompatibleRoomVersion(refused));
}

#[test]
fn proxy_none_has_no_configured_surface() {
	let config = config_from_toml("[global]\nproxy = \"none\"\n").expect("proxy config parses");
	let url = Url::parse("https://example.com/").expect("test URL parses");

	assert_eq!(config.proxy.hosts().count(), 0);
	assert!(!config.proxy.intercepts(&url));
}

#[test]
fn global_proxy_exposes_its_host_and_intercepts_http_urls() {
	let config = config_from_toml(
		"[global.proxy]\nglobal = { url = \"socks5h://proxy.internal:1080\" }\n",
	)
	.expect("proxy config parses");

	let http = Url::parse("http://example.com/").expect("test URL parses");
	let https = Url::parse("https://example.com/").expect("test URL parses");
	let ftp = Url::parse("ftp://example.com/").expect("test URL parses");

	assert_eq!(config.proxy.hosts().collect::<Vec<_>>(), ["proxy.internal"]);
	assert!(config.proxy.intercepts(&http));
	assert!(config.proxy.intercepts(&https));
	assert!(!config.proxy.intercepts(&ftp));
}

#[test]
fn domain_proxy_uses_the_configured_rule_for_both_surfaces() {
	let config = config_from_toml(
		"[global.proxy]\n[[global.proxy.by_domain]]\nurl = \
		 \"socks5h://proxy.internal:1080\"\ninclude = [\"*.example.com\"]\nexclude = \
		 [\"private.example.com\"]\n",
	)
	.expect("proxy config parses");

	let included = Url::parse("https://public.example.com/").expect("test URL parses");
	let excluded = Url::parse("https://private.example.com/").expect("test URL parses");
	let unrelated = Url::parse("https://example.org/").expect("test URL parses");

	assert_eq!(config.proxy.hosts().collect::<Vec<_>>(), ["proxy.internal"]);
	assert!(config.proxy.intercepts(&included));
	assert!(!config.proxy.intercepts(&excluded));
	assert!(!config.proxy.intercepts(&unrelated));
}

#[test]
fn environment_proxy_snapshot_preserves_scheme_and_no_proxy_rules() {
	let proxy = proxy_snapshot(&ProxyConfig::None, false, &[
		("HTTP_PROXY", "http://proxy.internal:8080"),
		("NO_PROXY", "EXAMPLE.COM,10.0.0.0/8,192.0.2.1,2001:db8::1,."),
	]);

	let http = Url::parse("http://matrix.org/").expect("test URL parses");
	let https = Url::parse("https://matrix.org/").expect("test URL parses");
	let domain_bypass = Url::parse("http://sub.example.com/").expect("test URL parses");
	let cidr_bypass = Url::parse("http://10.1.2.3/").expect("test URL parses");
	let ipv4_bypass = Url::parse("http://192.0.2.1/").expect("test URL parses");
	let ipv6_bypass = Url::parse("http://[2001:db8::1]/").expect("test URL parses");
	let trailing_dot_bypass = Url::parse("http://matrix.org./").expect("test URL parses");

	assert_eq!(proxy.hosts().collect::<Vec<_>>(), ["proxy.internal"]);
	assert!(proxy.intercepts(&http));
	assert!(!proxy.intercepts(&https));
	assert!(!proxy.intercepts(&domain_bypass));
	assert!(!proxy.intercepts(&cidr_bypass));
	assert!(!proxy.intercepts(&ipv4_bypass));
	assert!(!proxy.intercepts(&ipv6_bypass));
	assert!(!proxy.intercepts(&trailing_dot_bypass));
}

fn proxy_snapshot(config: &ProxyConfig, is_cgi: bool, vars: &[(&str, &str)]) -> ProxySnapshot {
	ProxySnapshot::with_vars(config, is_cgi, |name| {
		vars.iter()
			.find_map(|(key, value)| (*key == name).then(|| (*value).to_owned()))
	})
	.expect("proxy snapshot builds")
}

#[test]
fn environment_proxy_precedence_and_fallback_match_the_http_client() {
	let proxy = proxy_snapshot(&ProxyConfig::None, false, &[
		("HTTP_PROXY", "socks4://upper.internal:1080"),
		("http_proxy", "socks5h://lower.internal:1080"),
		("HTTPS_PROXY", "ftp://invalid.internal:21"),
		("https_proxy", "https://ignored.internal:8443"),
		("ALL_PROXY", "socks4a://fallback.internal:1080"),
		("all_proxy", "socks5://ignored-all.internal:1080"),
		("NO_PROXY", ".EXAMPLE.COM"),
		("no_proxy", "matrix.org"),
	]);

	let http = Url::parse("http://matrix.org/").expect("test URL parses");
	let https = Url::parse("https://matrix.org/").expect("test URL parses");
	let bypass = Url::parse("https://sub.example.com/").expect("test URL parses");
	let local_alias = Url::parse("http://upper.internal/").expect("test URL parses");
	let remote_alias = Url::parse("https://fallback.internal/").expect("test URL parses");

	assert_eq!(proxy.hosts().collect::<Vec<_>>(), ["upper.internal", "fallback.internal"]);
	assert!(proxy.intercepts(&http));
	assert!(proxy.intercepts(&https));
	assert!(!proxy.intercepts(&bypass));
	assert!(proxy.resolver_alias(&local_alias));
	assert!(!proxy.resolver_alias(&remote_alias));
}

#[test]
fn environment_proxy_uri_metadata_matches_the_http_client_parser() {
	let is_cgi = false;

	for (proxy_url, proxy_host, endpoint, resolver_alias) in [
		(
			"socks5://no-port.internal",
			"no-port.internal",
			"https://no-port.internal/",
			true,
		),
		(
			"http://odd-port.internal:notaport",
			"odd-port.internal",
			"https://odd-port.internal/",
			false,
		),
		("http://[v1.proxy]", "v1.proxy", "https://v1.proxy/", false),
	] {
		let proxy = proxy_snapshot(&ProxyConfig::None, is_cgi, &[("ALL_PROXY", proxy_url)]);
		let request = Url::parse("https://matrix.org/").expect("test URL parses");
		let endpoint = Url::parse(endpoint).expect("test URL parses");

		assert_eq!(proxy.hosts().collect::<Vec<_>>(), [proxy_host]);
		assert!(proxy.intercepts(&request));
		assert_eq!(proxy.resolver_alias(&endpoint), resolver_alias);
		assert_eq!(
			parse_environment_proxy_url(proxy_url).and_then(|url| url.port_or_known_default()),
			Some(80),
		);
	}
}

#[test]
fn environment_proxy_credentials_preserve_empty_passwords() {
	for proxy_url in ["http://Aladdin@proxy.internal", "socks5://Aladdin:@proxy.internal"] {
		let proxy =
			parse_environment_proxy_url(proxy_url).expect("credentialed proxy URL parses");

		assert_eq!(proxy.username(), "Aladdin");
		assert_eq!(proxy.password(), None);
	}

	let proxy = parse_environment_proxy_url("http://user:password@proxy.internal")
		.expect("credentialed proxy URL parses");

	assert_eq!(proxy.username(), "user");
	assert_eq!(proxy.password(), Some("password"));
}

#[test]
fn environment_proxy_ip_endpoints_do_not_enter_dns_exemptions() {
	let is_cgi = false;

	for proxy_url in ["http://192.0.2.1:8080", "http://[2001:db8::1]:8080"] {
		let proxy = proxy_snapshot(&ProxyConfig::None, is_cgi, &[("ALL_PROXY", proxy_url)]);
		let request = Url::parse("https://matrix.org/").expect("test URL parses");

		assert_eq!(proxy.hosts().count(), 0);
		assert!(proxy.intercepts(&request));
	}
}

#[test]
fn lowercase_environment_proxy_variables_are_supported() {
	let proxy = proxy_snapshot(&ProxyConfig::None, false, &[
		("http_proxy", "socks5://http.internal:1080"),
		("https_proxy", "socks5h://https.internal:1080"),
		("no_proxy", "example.com"),
	]);
	let fallback = proxy_snapshot(&ProxyConfig::None, false, &[(
		"all_proxy",
		"socks4a://all.internal:1080",
	)]);

	let http = Url::parse("http://matrix.org/").expect("test URL parses");
	let https = Url::parse("https://matrix.org/").expect("test URL parses");
	let bypass = Url::parse("https://sub.example.com/").expect("test URL parses");

	assert_eq!(proxy.hosts().collect::<Vec<_>>(), ["http.internal", "https.internal"]);
	assert!(proxy.intercepts(&http));
	assert!(proxy.intercepts(&https));
	assert!(!proxy.intercepts(&bypass));
	assert_eq!(fallback.hosts().collect::<Vec<_>>(), ["all.internal"]);
	assert!(fallback.intercepts(&http));
	assert!(fallback.intercepts(&https));
}

#[test]
fn environment_all_proxy_deduplicates_the_endpoint_host() {
	let proxy =
		proxy_snapshot(&ProxyConfig::None, false, &[("ALL_PROXY", "proxy.internal:8080")]);

	let http = Url::parse("http://matrix.org/").expect("test URL parses");
	let https = Url::parse("https://matrix.org/").expect("test URL parses");

	assert_eq!(proxy.hosts().collect::<Vec<_>>(), ["proxy.internal"]);
	assert!(proxy.intercepts(&http));
	assert!(proxy.intercepts(&https));
}

#[test]
fn environment_proxy_snapshot_is_disabled_for_cgi() {
	let proxy = proxy_snapshot(&ProxyConfig::None, true, &[(
		"ALL_PROXY",
		"socks5h://proxy.internal:1080",
	)]);

	let url = Url::parse("https://example.com/").expect("test URL parses");

	assert_eq!(proxy.hosts().count(), 0);
	assert!(!proxy.intercepts(&url));
}

#[test]
fn resolver_alias_recognizes_direct_endpoint_destinations() {
	let config = config_from_toml(
		"[global.proxy]\n[[global.proxy.by_domain]]\nurl = \
		 \"socks5h://proxy.internal:1080\"\ninclude = [\"*.example.com\"]\n",
	)
	.expect("proxy config parses");

	let proxy = proxy_snapshot(&config.proxy, false, &[]);
	let alias = Url::parse("https://proxy.internal/").expect("test URL parses");
	let proxied = Url::parse("https://public.example.com/").expect("test URL parses");
	let unrelated = Url::parse("https://example.org/").expect("test URL parses");

	assert!(proxy.resolver_alias(&alias));
	assert!(!proxy.resolver_alias(&proxied));
	assert!(!proxy.resolver_alias(&unrelated));
}

#[test]
fn resolver_alias_tracks_the_selected_dns_mode() {
	let alias = Url::parse("https://proxy.internal/").expect("test URL parses");

	for (scheme, expected) in [
		("socks4", true),
		("socks5", true),
		("socks4a", false),
		("socks5h", false),
		("http", false),
		("https", false),
	] {
		let toml =
			format!("[global.proxy]\nglobal = {{ url = \"{scheme}://proxy.internal:1080\" }}\n");

		let config = config_from_toml(&toml).expect("proxy config parses");
		let proxy = proxy_snapshot(&config.proxy, false, &[]);

		assert_eq!(proxy.resolver_alias(&alias), expected, "proxy scheme {scheme}");
	}
}

#[test]
fn resolver_alias_uses_the_first_matching_domain_proxy() {
	let local_first = config_from_toml(
		"[global.proxy]\n[[global.proxy.by_domain]]\nurl = \
		 \"socks5://proxy.internal:1080\"\n[[global.proxy.by_domain]]\nurl = \
		 \"socks5h://proxy.internal:1080\"\n",
	)
	.expect("proxy config parses");

	let remote_first = config_from_toml(
		"[global.proxy]\n[[global.proxy.by_domain]]\nurl = \
		 \"socks5h://proxy.internal:1080\"\n[[global.proxy.by_domain]]\nurl = \
		 \"socks5://proxy.internal:1080\"\n",
	)
	.expect("proxy config parses");

	let alias = Url::parse("https://proxy.internal/").expect("test URL parses");

	let local = proxy_snapshot(&local_first.proxy, false, &[]);
	let remote = proxy_snapshot(&remote_first.proxy, false, &[]);

	assert!(local.resolver_alias(&alias));
	assert!(!remote.resolver_alias(&alias));
}

#[test]
fn explicit_proxy_suppresses_environment_proxy_rules() {
	let config = config_from_toml(
		"[global.proxy]\n[[global.proxy.by_domain]]\nurl = \
		 \"socks5h://configured.internal:1080\"\ninclude = [\"*.example.com\"]\n",
	)
	.expect("proxy config parses");

	let proxy = proxy_snapshot(&config.proxy, false, &[(
		"ALL_PROXY",
		"http://environment.internal:8080",
	)]);

	let unrelated = Url::parse("https://example.org/").expect("test URL parses");

	assert_eq!(proxy.hosts().collect::<Vec<_>>(), ["configured.internal"]);
	assert!(!proxy.intercepts(&unrelated));
}

#[test]
fn environment_no_proxy_star_bypasses_domains_but_not_ip_addresses() {
	let proxy = proxy_snapshot(&ProxyConfig::None, false, &[
		("ALL_PROXY", "http://proxy.internal:8080"),
		("NO_PROXY", "*"),
	]);

	let domain = Url::parse("https://example.com/").expect("test URL parses");
	let ip = Url::parse("https://127.0.0.1/").expect("test URL parses");

	assert_eq!(proxy.hosts().collect::<Vec<_>>(), ["proxy.internal"]);
	assert!(!proxy.intercepts(&domain));
	assert!(proxy.intercepts(&ip));
}

#[test]
fn environment_no_proxy_endpoint_is_a_resolver_alias() {
	let proxy = proxy_snapshot(&ProxyConfig::None, false, &[
		("HTTP_PROXY", "http://proxy.internal:8080"),
		("NO_PROXY", "proxy.internal"),
	]);

	let url = Url::parse("http://proxy.internal/").expect("test URL parses");

	assert!(proxy.resolver_alias(&url));
}

#[test]
fn unsupported_configured_proxy_scheme_is_rejected() {
	for toml in [
		"[global.proxy]\nglobal = { url = \"ftp://proxy.internal:21\" }\n",
		"[global.proxy]\n[[global.proxy.by_domain]]\nurl = \"ftp://proxy.internal:21\"\ninclude \
		 = [\"*\"]\n",
	] {
		let config = config_from_toml(toml).expect("proxy config parses");
		let url = Url::parse("https://example.com/").expect("test URL parses");

		assert!(!config.proxy.intercepts(&url));
		config
			.proxy
			.to_proxy()
			.expect_err("unsupported proxy scheme must fail");
		assert!(ProxySnapshot::with_vars(&config.proxy, false, |_| None).is_err());
	}
}

#[test]
fn proxy_snapshots_own_their_configured_and_environment_generations() {
	let original_url = Url::parse("socks5://configured.internal:1080").expect("test URL parses");
	let mut configured = ProxyConfig::Global { url: original_url };
	let configured_snapshot = proxy_snapshot(&configured, false, &[]);

	configured = ProxyConfig::None;
	assert!(matches!(configured, ProxyConfig::None));

	let configured_url = Url::parse("https://configured.internal/").expect("test URL parses");
	assert_eq!(configured_snapshot.hosts().collect::<Vec<_>>(), ["configured.internal"]);
	assert!(configured_snapshot.intercepts(&configured_url));
	assert!(configured_snapshot.resolver_alias(&configured_url));

	let environment_url = RefCell::new("socks5://environment.internal:1080");
	let environment_snapshot = ProxySnapshot::with_vars(&ProxyConfig::None, false, |name| {
		(name == "ALL_PROXY").then(|| environment_url.borrow().to_string())
	})
	.expect("proxy snapshot builds");

	*environment_url.borrow_mut() = "http://changed.internal:8080";

	let environment_url = Url::parse("https://environment.internal/").expect("test URL parses");
	assert_eq!(environment_snapshot.hosts().collect::<Vec<_>>(), ["environment.internal"]);
	assert!(environment_snapshot.intercepts(&environment_url));
	assert!(environment_snapshot.resolver_alias(&environment_url));
}

#[test]
fn default_ip_range_denylist_covers_the_unspecified_addresses() {
	let denylist: Vec<IPAddress> = Network::default()
		.http
		.ip_range_denylist
		.iter()
		.map(|cidr| IPAddress::parse(cidr).expect("default denylist range parses"))
		.collect();

	for address in ["0.0.0.0", "::"] {
		let ip = IPAddress::parse(address).expect("test address parses");

		assert!(denylist.iter().any(|cidr| cidr.includes(&ip)), "{address} is not denied");
	}
}

/// The shipped Argon2id cost is the OWASP recommendation the argon2 crate
/// also carries as its own default.
///
/// Pinning one to the other makes a crate bump that moves the recommendation
/// a decision rather than a silent change to how every new password is
/// stored.
#[test]
fn argon2_defaults_are_the_owasp_recommendation() {
	let costs = Argon2::default();

	assert_eq!(costs.m_cost, Params::DEFAULT_M_COST);
	assert_eq!(costs.t_cost, Params::DEFAULT_T_COST);
	assert_eq!(costs.p_cost, Params::DEFAULT_P_COST);
}

/// A configured cost reaches the parameters a stored hash records.
///
/// The interoperability test images set a cheap cost in their own TOML, so
/// this path is what makes them cheap. A hash carries its own parameters, so
/// its encoded prefix is the observable proof the setting arrived.
#[test]
fn a_configured_cost_reaches_the_stored_hash() {
	let config = config_from_toml("[global]\nargon2_m_cost = 64\nargon2_t_cost = 1\n")
		.expect("the test-image cost should parse");

	check(&config).expect("a cheap but valid cost should pass the config check");

	let digest = password("temp123", config.password_hash_cost()).expect("digest");

	assert!(digest.starts_with("$argon2id$v=19$m=64,t=1,p=1$"), "{digest}");
	verify_password("temp123", &digest).expect("verified");
}

/// A cost Argon2id cannot accept fails startup rather than every registration.
///
/// The error names the directive at fault, so a memory floor violation, a zero
/// pass count, and a zero lane count each point at their own key.
#[test]
fn an_impossible_cost_fails_the_config_check() {
	for (toml, key) in [
		(
			"[global]\nargon2_m_cost = 8\nargon2_p_cost = 4\n",
			"authentication.argon2.m_cost",
		),
		("[global]\nargon2_t_cost = 0\n", "authentication.argon2.t_cost"),
		("[global]\nargon2_p_cost = 0\n", "authentication.argon2.p_cost"),
	] {
		let config = config_from_toml(toml).expect("the config should parse");
		let error = check(&config).expect_err("the cost should be rejected");
		let directive = format!("'{key}' directive");

		assert!(error.to_string().contains(&directive), "{error}");
	}
}

/// A cost below the weakest OWASP pair passes the check with a warning.
///
/// The interoperability test images run at such a cost on purpose, so the
/// warning is the only in-server signal that new hashes are weaker than the
/// default.
#[test]
fn a_weak_cost_passes_the_config_check_with_a_warning() {
	for (toml, warns) in [
		("[global]\n", false),
		("[global]\nargon2_m_cost = 64\nargon2_t_cost = 1\n", true),
	] {
		let (result, logs) = check_toml(toml);

		result.expect("a valid cost should pass the config check");
		assert_eq!(logs.contains("below the weakest OWASP"), warns, "{toml}");
	}
}

/// A Sentry traces sample rate outside the unit interval fails the check.
///
/// The Sentry client panics on such a value at initialization, so the check
/// turns that into a configuration error. The rate is left alone when Sentry
/// is disabled.
#[test]
fn an_out_of_range_sentry_sample_rate_fails_the_config_check() {
	const SENTRY: &str =
		"[global]\nsentry = true\nsentry_endpoint = \"https://key@sentry.example/1\"\n";

	for (toml, valid) in [
		(format!("{SENTRY}sentry_traces_sample_rate = 1.5\n"), false),
		(format!("{SENTRY}sentry_traces_sample_rate = -0.5\n"), false),
		(format!("{SENTRY}sentry_traces_sample_rate = nan\n"), false),
		(format!("{SENTRY}sentry_traces_sample_rate = 1.0\n"), true),
		(format!("{SENTRY}sentry_traces_sample_rate = 0.0\n"), true),
		("[global]\nsentry_traces_sample_rate = 1.5\n".to_owned(), true),
	] {
		let config = config_from_toml(&toml).expect("the config should parse");

		assert_verdict(&toml, check(&config), valid, "telemetry.sentry.traces_sample_rate");
	}
}

/// An enabled JWT login fails the check in a build without JWT login support.
///
/// The refusal names the `jwt_login` feature and covers startup and reload
/// alike. A disabled JWT table passes with its other keys set, since no key
/// conversion runs.
#[cfg(not(feature = "jwt_login"))]
#[test]
fn jwt_login_needs_the_build_feature() {
	const ENABLED: &str = "[global.jwt]\nenable = true\nkey = \"k\"\n";

	for (toml, valid) in [
		("[global]\n", true),
		("[global.jwt]\nformat = \"bogus\"\nkey = \"k\"\n", true),
		(ENABLED, false),
	] {
		let config = config_from_toml(toml).expect("the config should parse");

		assert_verdict(toml, check(&config), valid, "jwt.enable");
		assert_verdict(toml, reload(&default_config(), &config), valid, "jwt.enable");
	}

	let enabled = config_from_toml(ENABLED).expect("the config should parse");
	let error = check(&enabled)
		.expect_err("JWT login should fail the check")
		.to_string();

	assert!(error.contains("\"jwt_login\""), "{error}");
}

fn assert_verdict<T: Debug>(row: &str, result: Result<T>, valid: bool, field: &str) {
	assert_eq!(result.is_ok(), valid, "{row}: {result:?}");

	if let Err(error) = result {
		let directive = format!("'{field}' directive");
		let error = error.to_string();

		assert!(error.contains(&directive), "{row}: {error}");
	}
}

/// An enabled JWT login fails the check with an unknown key format.
///
/// Every documented spelling passes regardless of letter case, the older
/// HMACB64 included. A disabled or absent JWT table is left alone, since its
/// format may be empty.
#[cfg(feature = "jwt_login")]
#[test]
fn an_unknown_jwt_key_format_fails_the_config_check() {
	const ENABLED: &str = "[global.jwt]\nenable = true\nkey = \"secret\"\n";

	for (toml, valid) in [
		("[global]\n".to_owned(), true),
		("[global.jwt]\nformat = \"bogus\"\n".to_owned(), true),
		(ENABLED.to_owned(), true),
		(format!("{ENABLED}format = \"hmac\"\n"), true),
		(format!("{ENABLED}format = \"B64HMAC\"\n"), true),
		(format!("{ENABLED}format = \"HMACB64\"\n"), true),
		(format!("{ENABLED}format = \"ECDSA\"\n"), true),
		(format!("{ENABLED}format = \"EdDSA\"\n"), true),
		(format!("{ENABLED}format = \"bogus\"\n"), false),
		(format!("{ENABLED}format = \"\"\n"), false),
	] {
		let config = config_from_toml(&toml).expect("the config should parse");

		assert_verdict(&toml, check(&config), valid, "jwt.format");
	}
}

/// An enabled JWT login with an empty key fails the check at startup and reload.
///
/// No key format can use an empty key, so each one is refused. A disabled JWT
/// table keeps the default empty key.
#[cfg(feature = "jwt_login")]
#[test]
fn an_empty_jwt_key_fails_the_config_check() {
	const ENABLED: &str = "[global.jwt]\nenable = true\n";

	for (toml, valid) in [
		("[global.jwt]\nkey = \"\"\n".to_owned(), true),
		(format!("{ENABLED}key = \"k\"\n"), true),
		(ENABLED.to_owned(), false),
		(format!("{ENABLED}key = \"\"\n"), false),
		(format!("{ENABLED}format = \"B64HMAC\"\n"), false),
		(format!("{ENABLED}format = \"ECDSA\"\n"), false),
		(format!("{ENABLED}format = \"EDDSA\"\n"), false),
	] {
		let config = config_from_toml(&toml).expect("the config should parse");

		assert_verdict(&toml, check(&config), valid, "jwt.key");
		assert_verdict(&toml, reload(&default_config(), &config), valid, "jwt.key");
	}
}

/// The key conversions refuse an empty key themselves in either shared-secret
/// format.
///
/// jsonwebtoken refuses an empty secret too, but its message does not name the
/// cause, so each refusal must carry the conversions' own message. The rows
/// leave JWT login disabled, since the conversions must not rely on the config
/// check.
#[cfg(feature = "jwt_login")]
#[test]
fn jwt_key_conversions_refuse_an_empty_key() {
	const EMPTY_KEY_REFUSAL: &str = "JWT key is empty";

	for (format, key, valid) in [
		("HMAC", "", false),
		("B64HMAC", "", false),
		("HMAC", "c2VjcmV0", true),
		("B64HMAC", "c2VjcmV0", true),
	] {
		let config = JwtConfig {
			key: key.to_owned(),
			format: format.to_owned(),
			..Default::default()
		};

		let row = format!("{format} {key:?}");

		assert_refusal(&row, config.decoding_key(), valid, "jwt.key", EMPTY_KEY_REFUSAL);
		assert_refusal(&row, config.encoding_key(), valid, "jwt.key", EMPTY_KEY_REFUSAL);
	}
}

#[cfg(feature = "jwt_login")]
fn assert_refusal<T: Debug>(row: &str, result: Result<T>, valid: bool, field: &str, cause: &str) {
	if let Err(error) = &result {
		assert!(error.to_string().contains(cause), "{row}: {error}");
	}

	assert_verdict(row, result, valid, field);
}

/// A documented default is published to operators through the generated
/// tuwunel-example.toml, so one that disagrees with the code hands out a value
/// the server never uses. Only integer defaults are compared; prose such as
/// "varies by system" and non-literal bodies are out of reach here.
#[test]
fn documented_defaults_match_the_code() {
	const SOURCES: [&str; 30] = [
		include_str!("mod.rs"),
		include_str!("rocksdb.rs"),
		include_str!("cache.rs"),
		include_str!("database.rs"),
		include_str!("runtime.rs"),
		include_str!("http.rs"),
		include_str!("network.rs"),
		include_str!("media.rs"),
		include_str!("federation.rs"),
		include_str!("rooms.rs"),
		include_str!("sending.rs"),
		include_str!("authentication.rs"),
		include_str!("directory.rs"),
		include_str!("encryption.rs"),
		include_str!("profile.rs"),
		include_str!("registration.rs"),
		include_str!("admin.rs"),
		include_str!("appservice_client.rs"),
		include_str!("client.rs"),
		include_str!("compatibility.rs"),
		include_str!("configuration.rs"),
		include_str!("logging.rs"),
		include_str!("presence.rs"),
		include_str!("push.rs"),
		include_str!("read_receipts.rs"),
		include_str!("rendezvous.rs"),
		include_str!("telemetry.rs"),
		include_str!("tracing.rs"),
		include_str!("turn.rs"),
		include_str!("typing.rs"),
	];

	const SERDE_DEFAULT: &str = "#[serde(default = \"";

	let compared: Vec<(&str, u64, u64)> = SOURCES
		.into_iter()
		.flat_map(|source| {
			let lines: Vec<&str> = source.lines().collect();
			let bodies: BTreeMap<&str, &str> = SOURCES[0]
				.lines()
				.chain(lines.iter().copied())
				.filter_map(default_fn_body)
				.collect();

			source
				.lines()
				.enumerate()
				.filter_map(move |(at, line)| {
					let name = line
						.trim()
						.strip_prefix(SERDE_DEFAULT)?
						.split('"')
						.next()?;

					let documented = documented_default(&lines, at)?;
					let actual = bodies.get(name).copied().and_then(eval_int)?;

					Some((name, documented, actual))
				})
		})
		.collect();

	let mismatched: Vec<String> = compared
		.iter()
		.filter(|(_, documented, actual)| documented != actual)
		.map(|(name, documented, actual)| {
			format!("{name}: documented {documented}, code returns {actual}")
		})
		.collect();

	assert!(
		mismatched.is_empty(),
		"documented defaults disagree with the code:\n  {}",
		mismatched.join("\n  ")
	);

	assert!(
		compared.len() >= 70,
		"only {} integer defaults were compared; the source parsing above has stopped matching \
		 and this test is no longer checking anything",
		compared.len()
	);
}

/// A one-line `fn default_x() -> T { body }`, as (`default_x`, `body`).
fn default_fn_body(line: &str) -> Option<(&str, &str)> {
	let rest = line.trim().strip_prefix("fn ")?;
	let (name, rest) = rest.split_once("()")?;
	let body = rest.split_once('{')?.1.rsplit_once('}')?.0;

	name.starts_with("default_")
		.then_some((name, body.trim()))
}

/// The nearest `/// default: N` in the doc comment above `at`.
fn documented_default(lines: &[&str], at: usize) -> Option<u64> {
	lines[..at]
		.iter()
		.rev()
		.take_while(|line| {
			let line = line.trim();
			line.starts_with("///") || line.starts_with("#[")
		})
		.find_map(|line| line.trim().strip_prefix("/// default: "))
		.and_then(leading_int)
}

/// The leading integer, ignoring any trailing prose such as "86400 (24 hours)".
fn leading_int(text: &str) -> Option<u64> {
	let end = text
		.find(|c: char| !c.is_ascii_digit())
		.unwrap_or(text.len());

	text.split_at(end).0.parse().ok()
}

/// Integer literals joined by `+` and `*`; a call, float or bool yields None.
fn eval_int(body: &str) -> Option<u64> {
	body.split('+')
		.map(|term| {
			term.split('*')
				.map(int_literal)
				.try_fold(1_u64, |acc, factor| acc.checked_mul(factor?))
		})
		.try_fold(0_u64, |acc, term| acc.checked_add(term?))
}

/// `1024_u16`, `60`, `10_000`; anything else yields None.
fn int_literal(token: &str) -> Option<u64> {
	const INT_SUFFIX: [&str; 11] =
		["", "u8", "u16", "u32", "u64", "usize", "i8", "i16", "i32", "i64", "isize"];

	let token = token.trim();
	let digits: String = token
		.chars()
		.take_while(|c| c.is_ascii_digit() || *c == '_')
		.filter(char::is_ascii_digit)
		.collect();

	let suffix = token.trim_start_matches(|c: char| c.is_ascii_digit() || c == '_');

	INT_SUFFIX
		.contains(&suffix)
		.and_then(|| digits.parse().ok())
}
