//! Tests that a retired option warns, passes a strict start, and sets nothing.
//!
//! A strict start refuses any key it does not know, so an operator whose file
//! still names a retired option would be locked out by an upgrade. The patterns
//! that admit one must admit nothing else, or a misspelled option would pass.

use std::iter::empty;

use super::{
	check_toml, check_with_captured_logs, config_from_toml, default_config, hierarchy::isolated,
};
use crate::config::Config;

// Each retired key's section, its name there, and its whole path. A cache option
// has a grouped and a flat spelling.
const RETIRED: [(&str, &str, &str); 7] = [
	("global", "force_migration", "force_migration"),
	("global", "shortstatekey_cache_capacity", "shortstatekey_cache_capacity"),
	("global", "stateinfo_cache_capacity", "stateinfo_cache_capacity"),
	("global", "statekeyshort_cache_capacity", "statekeyshort_cache_capacity"),
	("global.cache", "shortstatekey_capacity", "cache.shortstatekey_capacity"),
	("global.cache", "stateinfo_capacity", "cache.stateinfo_capacity"),
	("global.cache", "statekeyshort_capacity", "cache.statekeyshort_capacity"),
];

#[test]
fn retired_keys_warn_and_pass_strict_mode() {
	let default = format!("{:?}", default_config().cache);

	for (section, key, path) in RETIRED {
		let document = strict(section, key);
		let config = config_from_toml(&document).expect("a retired key still parses");
		let (result, logs) = check_toml(&document);

		assert!(result.is_ok(), "{path} passes a strict start: {result:?}");
		assert!(warns_of(&logs, path), "{path} warns: {logs}");
		assert_eq!(format!("{:?}", config.cache), default, "{path} sizes no cache");
	}
}

#[test]
fn retired_variables_warn_and_pass_strict_mode() {
	let environment = [
		("TUWUNEL_CONFIGURATION__ERROR_ON_UNKNOWN_OPTS", "true"),
		("TUWUNEL_STATEINFO_CACHE_CAPACITY", "1"),
		("TUWUNEL_CACHE__STATEINFO_CAPACITY", "1"),
	];

	if !isolated(
		"config::tests::retired::retired_variables_warn_and_pass_strict_mode",
		&environment,
	) {
		return;
	}

	let raw = Config::load(empty()).expect("a retired variable still loads");
	let config = Config::new(&raw).expect("a retired variable still parses");
	let (result, logs) = check_with_captured_logs(&config);
	let default = format!("{:?}", default_config().cache);

	assert!(config.configuration.error_on_unknown_opts, "the start is strict");
	assert!(result.is_ok(), "both pass a strict start: {result:?}");
	assert_eq!(format!("{:?}", config.cache), default, "neither sizes a cache");

	for path in ["stateinfo_cache_capacity", "cache.stateinfo_capacity"] {
		assert!(warns_of(&logs, path), "{path} warns: {logs}");
	}
}

fn strict(section: &str, key: &str) -> String {
	format!("[global.configuration]\nerror_on_unknown_opts = true\n[{section}]\n{key} = 1\n")
}

fn warns_of(logs: &str, path: &str) -> bool {
	logs.contains(&format!("\"{path}\" is deprecated"))
}

#[test]
fn a_key_like_a_retired_one_is_unknown() {
	for (section, key, path) in RETIRED {
		// A pattern that left the dot unescaped would match a cache key run together.
		let joined = path
			.contains('.')
			.then(|| path.replace('.', "X"))
			.map(|joined| ("global", joined.clone(), joined));

		let longer = (section, format!("{key}_x"), format!("{path}_x"));
		let prefixed = ("global", format!("\"x{path}\""), format!("x{path}"));

		for (section, key, path) in [longer, prefixed].into_iter().chain(joined) {
			let (result, _) = check_toml(&strict(section, &key));
			let refused = result.is_err_and(|error| error.to_string().contains(&path));

			assert!(refused, "{path} fails a strict start as unknown");
		}
	}
}
