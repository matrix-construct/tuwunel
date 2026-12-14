use std::{env::temp_dir, fs::write, path::PathBuf};

use super::{check_toml, config_from_toml};
use crate::{
	Config,
	config::antispam::{Brand, Callback, Receiver, Warning},
	utils::random_string,
};

const MEOWLNIR_PATH: &str = "http://127.0.0.1:29339/_meowlnir/antispam/!management:example.com";

/// A generic receiver's table enabling the listed callbacks.
///
/// The callbacks are quoted TOML strings, comma-separated; an optional second
/// literal is appended to the table.
macro_rules! enabling {
	($callbacks:literal $(, $rest:literal)?) => {
		concat!(
			"[global.antispam.bot]\nbase_url = \"http://h/c\"\nauthorization = \"s\"\n",
			"enabled_callbacks = [",
			$callbacks,
			"]\n",
			$($rest)?
		)
	};
}

/// The receivers of the configuration chapter load and pass the check.
///
/// Each resolves its callback prefix, callbacks, secret and defaults.
#[test]
fn documented_receivers_load() {
	let file = secret_file("meowlnir-secret\n");
	let toml = format!(
		r#"
[global.antispam.community.meowlnir]
base_url = "http://127.0.0.1:29339"
management_room = "!managementroom:example.com"
authorization_file = "{file}"

[global.antispam.server.draupnir]
base_url = "http://localhost:8080"
authorization = "secret"

[global.antispam.other]
base_url = "https://antispam.example.com/callbacks/"
authorization = "other-secret"
enabled_callbacks = ["user_may_invite"]
fail_open = {{ user_may_invite = true }}
"#,
		file = file.display(),
	);

	let config = checked(&toml);
	let community = &config.antispam["community"];
	let server = &config.antispam["server"];
	let other = &config.antispam["other"];

	assert_eq!(
		community.prefix(),
		"http://127.0.0.1:29339/_meowlnir/antispam/!managementroom:example.com"
	);

	assert_eq!(community.callbacks(), Brand::Meowlnir.callbacks());
	assert_eq!(server.prefix(), "http://localhost:8080/api/1/spam_check");
	assert_eq!(server.authorization.as_deref(), Some("secret"));
	assert_eq!(other.prefix(), "https://antispam.example.com/callbacks");
	assert_eq!(other.callbacks(), [Callback::UserMayInvite]);
	assert!(other.fails_open(Callback::UserMayInvite));
	assert_eq!(other.timeout, 10);
}

fn checked(toml: &str) -> Config {
	let (result, _) = check_toml(toml);

	result.expect("passes the check");
	config_from_toml(toml).expect("loads")
}

/// Blocks written for another server's built-in caller load unchanged.
///
/// An entry named `meowlnir` or `draupnir` resolves to that brand, its
/// `secret` read as the bearer secret.
#[test]
fn foreign_blocks_resolve_to_their_brands() {
	let toml = r#"
[global.antispam.meowlnir]
base_url = "http://127.0.0.1:29339"
secret = "meowlnir-secret"
management_room = "!management:example.com"
check_all_joins = false

[global.antispam.draupnir]
base_url = "http://localhost:8080/"
secret = "draupnir-secret"
"#;

	let config = checked(toml);
	let meowlnir = &config.antispam["meowlnir"];
	let draupnir = &config.antispam["draupnir"];

	assert_eq!(meowlnir.brand, Some(Brand::Meowlnir));
	assert_eq!(meowlnir.prefix(), MEOWLNIR_PATH);
	assert_eq!(meowlnir.callbacks(), [
		Callback::FederatedUserMayInvite,
		Callback::UserMayJoinRoom
	]);

	assert_eq!(meowlnir.authorization.as_deref(), Some("meowlnir-secret"));
	assert_eq!(draupnir.brand, Some(Brand::Draupnir));
	assert_eq!(draupnir.prefix(), "http://localhost:8080/api/1/spam_check");
	assert_eq!(draupnir.callbacks(), [Callback::UserMayInvite, Callback::UserMayJoinRoom]);
	assert_eq!(draupnir.authorization.as_deref(), Some("draupnir-secret"));
}

/// A Meowlnir receiver setting `check_all_joins`, under the table header given.
///
/// One fixture serves both of the brand's forms, a brand table under any ID
/// and the `[global.antispam.meowlnir]` shorthand, as a static string.
macro_rules! vetoing_meowlnir {
	($table:literal) => {
		concat!(
			"[global.antispam.",
			$table,
			"]\nbase_url = \"http://127.0.0.1:29339\"\nmanagement_room = \
			 \"!management:example.com\"\nsecret = \"s\"\ncheck_all_joins = true\n"
		)
	};
}

/// `check_all_joins = true` turns on the join veto for every receiver kind.
///
/// Each asks `accept_make_join` unlisted and loads; on Draupnir, which routes
/// no such callback, the veto failing closed warns. A Meowlnir route with no
/// callbacks listed asks the veto alone.
#[test]
fn check_all_joins_turns_on_the_veto() {
	let generic = enabling!("\"user_may_invite\"", "check_all_joins = true\n");

	for toml in [vetoing_meowlnir!("table.meowlnir"), vetoing_meowlnir!("meowlnir"), generic] {
		let config = checked(toml);
		let receiver = config
			.antispam
			.values()
			.next()
			.expect("one receiver");

		assert!(receiver.enables(Callback::AcceptMakeJoin), "{toml}");
		assert!(warnings(toml).is_empty(), "{toml}");
	}

	let auto = "[global.antispam.auto.meowlnir]\nbase_url = \
	            \"http://127.0.0.1:29339/_meowlnir/antispam/auto\"\nsecret = \
	            \"s\"\ncheck_all_joins = true\nenabled_callbacks = []\n";

	let config = checked(auto);
	let auto_route = &config.antispam["auto"];

	assert!(auto_route.enables(Callback::AcceptMakeJoin));
	assert!(!auto_route.enables(Callback::UserMayJoinRoom));
	assert!(warnings(auto).is_empty(), "{auto}");

	let draupnir = "[global.antispam.bot.draupnir]\nbase_url = \
	                \"http://localhost:8080\"\nsecret = \"s\"\ncheck_all_joins = true\n";

	let logs = warned(draupnir);

	assert!(logs.contains("Draupnir answers accept_make_join with a 404"), "{logs}");
	assert_eq!(warnings(draupnir), [Warning::Unrouted(Callback::AcceptMakeJoin)]);
}

/// A listed `accept_make_join` without `check_all_joins` is never asked, and
/// warns.
///
/// An omitted key and an explicit `false` are alike: the name alone sends
/// nothing.
#[test]
fn accept_make_join_listed_without_the_key_sends_nothing() {
	for toml in [
		enabling!("\"user_may_invite\", \"accept_make_join\""),
		enabling!("\"accept_make_join\"", "check_all_joins = false\n"),
	] {
		let config = checked(toml);
		let logs = warned(toml);

		assert!(!config.antispam["bot"].enables(Callback::AcceptMakeJoin), "{toml}");
		assert_eq!(warnings(toml), [Warning::Unvetoed], "{toml}");
		assert!(logs.contains("accept_make_join is sent only with check_all_joins"), "{logs}");
	}
}

/// A branded `base_url` with a path is the full callback prefix.
///
/// A root, even with one trailing `/`, takes the brand's path, and a Meowlnir
/// `management_room` keeps any path as a proxy prefix.
#[test]
fn branded_paths_resolve() {
	for (table, keys, prefix) in [
		("meowlnir", format!("base_url = \"{MEOWLNIR_PATH}\""), MEOWLNIR_PATH),
		(
			"draupnir",
			"base_url = \"https://example.com/draupnir/api/1/spam_check\"".to_owned(),
			"https://example.com/draupnir/api/1/spam_check",
		),
		(
			"draupnir",
			"base_url = \"http://localhost:8080/\"".to_owned(),
			"http://localhost:8080/api/1/spam_check",
		),
		(
			"meowlnir",
			"base_url = \"https://example.com/proxy/\"\nmanagement_room = \"!m:example.com\""
				.to_owned(),
			"https://example.com/proxy/_meowlnir/antispam/!m:example.com",
		),
	] {
		let toml = format!("[global.antispam.bot.{table}]\n{keys}\nsecret = \"s\"\n");
		let config = config_from_toml(&toml).expect("loads");

		assert_eq!(config.antispam["bot"].prefix(), prefix, "{toml}");
	}
}

/// A flat entry named after a brand is that brand.
///
/// It takes the brand's default callbacks, and a path in its `base_url` is
/// the full prefix.
#[test]
fn an_entry_named_after_a_brand_is_that_brand() {
	let toml = format!(
		"[global.antispam.meowlnir]\nbase_url = \"{MEOWLNIR_PATH}\"\nauthorization = \"s\"\n"
	);

	let config = config_from_toml(&toml).expect("loads");
	let meowlnir = &config.antispam["meowlnir"];

	assert_eq!(meowlnir.brand, Some(Brand::Meowlnir));
	assert_eq!(meowlnir.prefix(), MEOWLNIR_PATH);
	assert_eq!(meowlnir.callbacks(), Brand::Meowlnir.callbacks());
}

#[test]
fn an_explicit_list_replaces_the_brand_default() {
	let toml = "[global.antispam.bot.draupnir]\nbase_url = \"http://localhost:8080\"\nsecret = \
	            \"s\"\nenabled_callbacks = [\"user_may_join_room\"]\n";

	let config = config_from_toml(toml).expect("loads");

	assert_eq!(config.antispam["bot"].callbacks(), [Callback::UserMayJoinRoom]);
}

/// An entry no brand rule accepts fails the load.
///
/// The error carries the entry's key, which names the receiver, and the
/// setting at fault.
#[test]
fn misshapen_entries_fail_the_load() {
	for (toml, key) in [
		(
			"[global.antispam.bot]\nbase_url = \"http://h\"\n[global.antispam.bot.draupnir]\nsecret \
			 = \"s\"\n",
			"base_url is beside its draupnir table",
		),
		(
			"[global.antispam.bot.meowlnir]\nbase_url = \"http://h/p\"\n[global.antispam.bot.\
			 draupnir]\nbase_url = \"http://h\"\n",
			"both a meowlnir and a draupnir table",
		),
		(
			"[global.antispam.bot.policyserv]\nbase_url = \"http://h\"\n",
			"\"policyserv\" is not a known brand (meowlnir, draupnir)",
		),
		(
			"[global.antispam.bot.meowlnir]\nbase_url = \"http://127.0.0.1:29339\"\nsecret = \
			 \"s\"\n",
			"management_room is required",
		),
		(
			"[global.antispam.bot]\nbase_url = \"http://h/callbacks\"\nauthorization = \"s\"\n",
			"enabled_callbacks is required",
		),
	] {
		let error = load_error(toml);

		assert!(error.contains("global.antispam.bot"), "{error}");
		assert!(error.contains(key), "{error}");
	}
}

/// Every callback name the module defines loads.
///
/// Both `enabled_callbacks` and `fail_open` refuse an unknown name, and the
/// error names it.
#[test]
fn recognized_names_load_and_unknown_names_fail() {
	let names = Callback::ALL.map(Callback::as_str);
	let listed = names.map(|name| format!("\"{name}\"")).join(", ");
	let opened = names
		.map(|name| format!("{name} = true"))
		.join(", ");

	let toml = format!(
		"[global.antispam.bot]\nbase_url = \"http://h/c\"\nauthorization = \
		 \"s\"\nenabled_callbacks = [{listed}]\nfail_open = {{ {opened} }}\n"
	);

	let config = config_from_toml(&toml).expect("loads");

	assert!(names.contains(&"user_may_send_3pid_invite"));
	assert_eq!(config.antispam["bot"].callbacks(), Callback::ALL);

	let listed = "[global.antispam.bot]\nbase_url = \"http://h/c\"\nenabled_callbacks = \
	              [\"check_everything\"]\n";

	let opened = "[global.antispam.bot]\nbase_url = \"http://h/c\"\nenabled_callbacks = \
	              [\"user_may_invite\"]\nfail_open = { check_user_for_spam = true }\n";

	for (toml, key, name) in [
		(listed, "enabled_callbacks", "check_everything"),
		(opened, "fail_open", "check_user_for_spam"),
	] {
		let error = load_error(toml);

		assert!(error.contains("global.antispam.bot"), "{error}");
		assert!(error.contains(&format!("{key}: unknown variant")), "{error}");
		assert!(error.contains(name), "{error}");
	}
}

/// A malformed setting fails the load naming the receiver and its key.
///
/// A secret's error says only what was expected, so the value written never
/// reaches the log.
#[test]
fn malformed_settings_name_their_key() {
	for (toml, id, key) in [
		("[global.antispam.bot]\ntimeout = \"soon\"\n", "bot", "timeout"),
		("[global.antispam.bot]\nbase_url = 7\n", "bot", "base_url"),
		("[global.antispam.bot]\nauthorization_file = 3\n", "bot", "authorization_file"),
		("[global.antispam.bot]\ncheck_all_joins = \"yes\"\n", "bot", "check_all_joins"),
		(
			"[global.antispam.meowlnir]\nmanagement_room = \"lobby\"\n",
			"meowlnir",
			"management_room",
		),
	] {
		let error = load_error(toml);

		assert!(error.contains(&format!("global.antispam.{id}")), "{error}");
		assert!(error.contains(&format!("{key}: ")), "{error}");
	}

	let sentinel = "4815162342";
	let inline = format!("[global.antispam.bot]\nauthorization = {sentinel}\n");
	let branded =
		format!("[global.antispam.bot.meowlnir]\nsecret = {{ token = \"{sentinel}\" }}\n");

	for (toml, key) in [(inline, "authorization"), (branded, "secret")] {
		let error = load_error(&toml);

		assert!(error.contains(&format!("{key}: expected a string")), "{error}");
		assert!(!error.contains(sentinel), "{error}");
	}
}

/// The check refuses a receiver whose URL, secret or callbacks cannot work.
///
/// The refusal names the receiver and the setting.
#[test]
fn check_refuses_a_bad_receiver() {
	let blank = secret_file(" \n");
	let missing = temp_dir().join(format!("tuwunel-antispam-missing-{}", random_string(16)));
	let receiver = |keys: &str| {
		format!("[global.antispam.bot]\nenabled_callbacks = [\"user_may_invite\"]\n{keys}\n")
	};

	let colon = "base_url = \"https:receiver.example\"\nauthorization = \"s\"";
	let both = "base_url = \"http://h/c\"\nauthorization = \"s\"\nauthorization_file = \"/s\"";
	let unreadable = format!("base_url = \"http://h/c\"\nauthorization_file = {missing:?}");
	let empty = format!("base_url = \"http://h/c\"\nauthorization_file = {blank:?}");

	for (keys, key) in [
		("base_url = \"ftp://h/c\"\nauthorization = \"s\"", "base_url"),
		(colon, "base_url"),
		("base_url = \"http://\"\nauthorization = \"s\"", "base_url"),
		("base_url = \"https://h/c?tenant=a\"\nauthorization = \"s\"", "base_url"),
		("base_url = \"https://h/c#tag\"\nauthorization = \"s\"", "base_url"),
		("base_url = \"https://h/c?\"\nauthorization = \"s\"", "base_url"),
		("base_url = \"https://h/c#\"\nauthorization = \"s\"", "base_url"),
		(both, "authorization_file"),
		("base_url = \"http://h/c\"", "authorization"),
		("base_url = \"http://h/c\"\nauthorization = \"\"", "authorization"),
		(unreadable.as_str(), "unreadable"),
		(empty.as_str(), "is empty"),
	] {
		assert_refused(&receiver(keys), "bot", key);
	}

	let uncalled = "[global.antispam.bot]\nbase_url = \"http://h/c\"\nauthorization = \
	                \"s\"\nenabled_callbacks = []\n";

	assert_refused(uncalled, "bot", "enabled_callbacks");

	// An empty inline secret counts as unset, as it does when a request is sent.
	let file = secret_file("s\n");

	let keys =
		format!("base_url = \"http://h/c\"\nauthorization = \"\"\nauthorization_file = {file:?}");

	checked(&receiver(&keys));
}

#[test]
fn a_fail_open_entry_for_a_disabled_callback_loads() {
	let toml = "[global.antispam.bot]\nbase_url = \"http://h/c\"\nauthorization = \
	            \"s\"\nenabled_callbacks = [\"user_may_invite\"]\nfail_open = { \
	            user_may_join_room = false }\n";

	let config = checked(toml);

	assert!(!config.antispam["bot"].enables(Callback::UserMayJoinRoom));
}

/// A listed callback this server never asks warns and still loads.
///
/// The warning names the callback.
#[test]
fn unasked_names_warn() {
	let toml = "[global.antispam.bot]\nbase_url = \"http://h/c\"\nauthorization = \
	            \"s\"\nenabled_callbacks = [\"user_may_invite\", \"check_username_for_spam\", \
	            \"user_may_send_3pid_invite\"]\n";

	let logs = warned(toml);

	assert_eq!(warnings(toml), [
		Warning::Unasked(Callback::CheckUsernameForSpam),
		Warning::Unasked(Callback::UserMaySend3pidInvite),
	]);

	assert!(logs.contains("check_username_for_spam is never asked"), "{logs}");
}

/// `check_event_for_spam` is asked, so it loads without a warning.
///
/// The module README's `fail_open` for it loads too, and no brand's default
/// enables it, so a brand table alone never asks about events.
#[test]
fn the_event_check_loads_without_a_warning() {
	let toml =
		enabling!("\"check_event_for_spam\"", "fail_open = { check_event_for_spam = true }\n");

	loads_without_a_warning(toml);

	for brand in [Brand::Meowlnir, Brand::Draupnir] {
		assert!(
			!brand
				.callbacks()
				.contains(&Callback::CheckEventForSpam),
			"{brand:?}"
		);
	}
}

fn loads_without_a_warning(toml: &str) {
	let logs = warned(toml);

	assert!(warnings(toml).is_empty(), "{logs}");
	assert!(!logs.contains("never asked"), "{logs}");
}

#[test]
fn the_room_callbacks_load_without_a_warning() {
	loads_without_a_warning(enabling!(
		"\"user_may_create_room\", \"user_may_create_room_alias\", \"user_may_publish_room\""
	));
}

#[test]
fn the_login_callback_loads_without_a_warning() {
	loads_without_a_warning(enabling!("\"check_login_for_spam\""));
}

fn warned(toml: &str) -> String {
	let (result, logs) = check_toml(toml);

	result.expect("a warning rather than a refusal");
	logs
}

/// A Draupnir receiver warns of a callback Draupnir does not route.
///
/// A 404 refuses the action only when the callback fails closed, so only then
/// does it warn; the warning does not stop the server from starting.
#[test]
fn draupnir_warns_on_an_unrouted_closed_callback() {
	let draupnir = |fail_open: &str| {
		format!(
			"[global.antispam.bot.draupnir]\nbase_url = \"http://localhost:8080\"\nsecret = \
			 \"s\"\nenabled_callbacks = [\"user_may_create_room\"]\n{fail_open}"
		)
	};

	let closed = draupnir("fail_open = { user_may_create_room = false }\n");
	let open = draupnir("");
	let logs = warned(&closed);

	assert!(logs.contains("Draupnir answers user_may_create_room with a 404"), "{logs}");
	assert_eq!(warnings(&closed), [Warning::Unrouted(Callback::UserMayCreateRoom)]);
	assert!(warnings(&open).is_empty(), "{}", warned(&open));
}

#[test]
fn brand_defaults_are_unchanged() {
	assert_eq!(Brand::Meowlnir.callbacks(), [
		Callback::FederatedUserMayInvite,
		Callback::UserMayJoinRoom
	]);

	assert_eq!(Brand::Draupnir.callbacks(), [
		Callback::UserMayInvite,
		Callback::UserMayJoinRoom
	]);
}

fn assert_refused(toml: &str, id: &str, key: &str) {
	let (result, _) = check_toml(toml);
	let error = result
		.expect_err("the receiver is refused")
		.to_string();

	assert!(error.contains("antispam"), "{error}");
	assert!(error.contains(&format!("Receiver {id:?}")), "{error}");
	assert!(error.contains(key), "{toml}: {error}");
}

fn load_error(toml: &str) -> String {
	config_from_toml(toml)
		.err()
		.expect("the load fails")
		.to_string()
}

fn warnings(toml: &str) -> Vec<Warning> {
	let config = config_from_toml(toml).expect("loads");

	config
		.antispam
		.values()
		.flat_map(Receiver::warnings)
		.collect()
}

fn secret_file(contents: &str) -> PathBuf {
	let path = temp_dir().join(format!("tuwunel-antispam-{}", random_string(16)));

	write(&path, contents).expect("secret file written");

	path
}
