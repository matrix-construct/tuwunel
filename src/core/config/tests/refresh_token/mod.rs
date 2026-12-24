use super::{check_with_captured_logs, config_from_toml, reload};

const DAY: u64 = 60 * 60 * 24;
const TTL: &str = "authentication.refresh_token.ttl";
const ACCESS: &str = "authentication.access_token_ttl";

#[test]
fn a_short_idle_lifetime_is_raised_and_warned() {
	let working = config_from_toml("[global]").expect("the defaults load");
	let cases = [
		("disabled", (0, 7 * DAY, true), 0),
		("disabled and absolute", (0, 7 * DAY, false), 0),
		("shorter than the access token", (3 * DAY, 7 * DAY, true), 10 * DAY),
		("equal to the access token", (7 * DAY, 7 * DAY, true), 10 * DAY),
		("barely longer than the access token", (8 * DAY, 7 * DAY, true), 10 * DAY),
		("the minimum", (10 * DAY, 7 * DAY, true), 10 * DAY),
		("twice the access token", (14 * DAY, 7 * DAY, true), 14 * DAY),
		("short beside a short access token", (60, 300, true), 600),
		("long beside a short access token", (3600, 300, true), 3600),
		("absolute", (3 * DAY, 7 * DAY, false), 3 * DAY),
		("beside an unlimited access token", (1, u64::MAX, true), u64::MAX),
	];

	for (name, (ttl, access, idle_only), in_force) in cases {
		let toml = format!(
			"[global.authentication]\naccess_token_ttl = \
			 {access}\n[global.authentication.refresh_token]\nttl = {ttl}\nidle_only = \
			 {idle_only}\n"
		);

		let config = config_from_toml(&toml).expect(name);
		let (result, logs) = check_with_captured_logs(&config);
		let lifetime = format!("in_force={in_force}");
		let warned = [TTL, ACCESS, &lifetime]
			.into_iter()
			.all(|part| logs.contains(part));

		assert_eq!(config.authentication.refresh_token_ttl(), in_force, "{name}");
		assert_eq!(warned, in_force != ttl, "{name}: {logs}");
		assert_eq!(logs.contains(TTL), warned, "{name}: {logs}");

		result.expect(name);
		reload(&working, &config).expect(name);
	}
}
