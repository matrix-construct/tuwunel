use ruma::{OwnedUserId, api::client::room::create_room::v3::RoomPreset, user_id};

use super::{config_from_toml, reload};
use crate::config::{check::check, encryption::Encryption};

/// Each word forces encryption on the presets it documents, and on none while
/// encryption is not allowed.
///
/// The presets are, in order, private, trusted private and public.
#[test]
fn a_room_type_default_forces_encryption_by_preset() {
	let cases = [
		(true, None, [false, false, false]),
		(true, Some("none"), [false, false, false]),
		(true, Some("invite"), [true, true, false]),
		(true, Some("all"), [true, true, true]),
		(false, Some("all"), [false, false, false]),
	];

	for (allow, word, expected) in cases {
		let encryption = Encryption {
			allow,
			enabled_by_default_for_room_type: word.map(Into::into),
			..Default::default()
		};

		let forced =
			[RoomPreset::PrivateChat, RoomPreset::TrustedPrivateChat, RoomPreset::PublicChat]
				.map(|preset| encryption.forces(&preset));

		assert_eq!(forced, expected, "allow={allow} {word:?}");
	}
}

/// Only the accounts listed are protected, and none by default.
///
/// The server refuses to start or reload with an account of another server,
/// which it could never protect.
#[test]
fn protected_users_are_exact_and_local() {
	let config = |entry: &str| {
		let toml =
			format!("[global]\nserver_name = \"example.com\"\n\n[global.encryption]\n{entry}\n");

		config_from_toml(&toml).expect("the configuration loads")
	};

	let none: [OwnedUserId; 0] = [];
	let alice = user_id!("@alice:example.com");
	let default = config("");
	let listed = config("cross_signing_protected_users = [\"@alice:example.com\"]");
	let remote =
		config("cross_signing_protected_users = [\"@alice:example.com\", \"@bob:example.org\"]");

	assert_eq!(default.encryption.cross_signing_protected_users, none);
	assert!(!default.encryption.protects_cross_signing(alice));

	check(&listed).expect("a local account is accepted");
	assert!(listed.encryption.protects_cross_signing(alice));

	for other in [
		user_id!("@alice2:example.com"),
		user_id!("@Alice:example.com"),
		user_id!("@alice:example.org"),
	] {
		assert!(!listed.encryption.protects_cross_signing(other), "{other}");
	}

	for refused in [check(&remote), reload(&listed, &remote)] {
		let error = refused
			.expect_err("another server's account is refused")
			.to_string();

		assert!(error.contains("encryption.cross_signing_protected_users"), "{error}");
		assert!(error.contains("@bob:example.org"), "{error}");
	}
}
