use ruma::api::client::discovery::discover_support::Contact;

use super::{check_with_captured_logs, config_from_toml, reload};

const ROLE: &str = "is not a valid name";
const WITHHELD: &str = "left out of `/.well-known/matrix/support`";
const NO_ADDRESS: &str = "but no `email_address`";

const FINGERPRINT: &str = "openpgp4fpr:8B77919975EAFA5E2456EE03665FE73077489DB0";
const DNS: &str = "dns:HASH._openpgpkey.example.com?type=OPENPGPKEY";

#[test]
fn a_role_outside_the_grammar_becomes_the_catch_all() {
	for (role, published) in [
		("m.role.admin", "m.role.admin"),
		("m.role.security", "m.role.security"),
		("org.example.helpdesk", "org.example.helpdesk"),
		("Help Desk", "m.role.admin"),
		("", "m.role.admin"),
	] {
		for keys in [named, single] {
			let (contact, logs) = contact(&keys(role, "", "support@example.com"));

			assert_eq!(contact.role.as_str(), published, "{role}");
			assert_eq!(contact.email_address.as_deref(), Some("support@example.com"), "{role}");
			assert_eq!(logs.contains(ROLE), role != published, "{role}: {logs}");
		}
	}
}

#[test]
fn a_key_that_cannot_be_published_is_left_out() {
	for (key, published) in [
		("https://example.com/key.asc", Some("https://example.com/key.asc")),
		("HTTPS://example.com/key.asc", Some("https://example.com/key.asc")),
		(FINGERPRINT, Some(FINGERPRINT)),
		(DNS, Some(DNS)),
		("http://example.com/key.asc", None),
		("HTTP://example.com/key.asc", None),
		("data:application/pgp-keys;base64,bVFFTkJH", None),
	] {
		for keys in [named, single] {
			let (contact, logs) = contact(&keys("m.role.admin", key, "support@example.com"));

			assert_eq!(contact.pgp_key.as_deref(), published, "{key}");
			assert_eq!(logs.contains(WITHHELD), published.is_none(), "{key}: {logs}");
			assert!(!logs.contains(NO_ADDRESS), "{key}: {logs}");
		}
	}
}

// The key may be meant for another channel than mail, so it stays published.
#[test]
fn a_key_without_an_address_is_warned_about() {
	for keys in [named, single] {
		let (contact, logs) = contact(&keys("m.role.admin", FINGERPRINT, ""));

		assert_eq!(contact.pgp_key.as_deref(), Some(FINGERPRINT));
		assert!(logs.contains(NO_ADDRESS), "{logs}");
	}
}

fn named(role: &str, key: &str, email: &str) -> String {
	let names = ["role", "matrix_id", "pgp_key", "email_address"];
	let values = [role, "@help:example.com", key, email];

	table("well_known.support_contact.help", names, values)
}

fn single(role: &str, key: &str, email: &str) -> String {
	let names = ["support_role", "support_mxid", "support_pgp_key", "support_email"];
	let values = [role, "@help:example.com", key, email];

	table("well_known", names, values)
}

fn table(name: &str, settings: [&str; 4], values: [&str; 4]) -> String {
	settings
		.into_iter()
		.zip(values)
		.filter(|(setting, value)| setting.ends_with("role") || !value.is_empty())
		.fold(format!("[global.{name}]\n"), |toml, (setting, value)| {
			format!("{toml}{setting} = \"{value}\"\n")
		})
}

fn contact(toml: &str) -> (Contact, String) {
	let config = config_from_toml(toml).expect("the contact loads");
	let (result, logs) = check_with_captured_logs(&config);

	result.expect("the contact is accepted");
	reload(&config, &config).expect("the contact is accepted by a reload");

	let contact = config
		.well_known
		.get_contacts()
		.next()
		.expect("the contact is published");

	(contact, logs)
}
