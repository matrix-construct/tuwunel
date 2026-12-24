use ruma::api::client::room::create_room::v3::RoomPreset;

use crate::config::encryption::Encryption;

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
