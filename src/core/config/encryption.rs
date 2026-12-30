//! Configures encrypted rooms and device-key distribution.
//!
//! Room defaults select when encryption is enabled automatically. Key
//! limits and update-recipient policy govern device encryption data.

use ruma::{OwnedUserId, UserId, api::client::room::create_room::v3::RoomPreset};
use serde::Deserialize;
use tuwunel_macros::config_example_generator;

use super::true_fn;

/// End-to-end encryption
///
/// Controls whether local users may use end-to-end encryption, whether the
/// server turns it on by itself in new rooms, and how device keys are
/// shared. Encryption is allowed by default, and with
/// `enabled_by_default_for_room_type` at its default the server never
/// enables it on its own; clients decide per room.
///
/// Tips:
/// - `enabled_by_default_for_room_type` ignores `is_direct` and the join
///   rule: `invite` applies to every room created with the `private_chat`
///   or `trusted_private_chat` preset, DM or not. A client that sends no
///   preset gets `private_chat` unless it asks to list the room in the
///   public directory (`visibility` set to `public`). A client can also set
///   a public join rule when it creates the room, so a room anyone can join
///   may still be encrypted.
/// - `allow = false` also stops local users from sending encrypted messages
///   in rooms that are already encrypted.
#[expect(rustdoc::broken_intra_doc_links, rustdoc::bare_urls)]
#[derive(Clone, Debug, Deserialize)]
#[config_example_generator(
	filename = "tuwunel-example.toml",
	section = "global.encryption",
	group = "true"
)]
pub struct Encryption {
	/// Allows encrypted rooms and events.
	///
	/// reloadable: yes
	/// legacy: allow_encryption
	#[serde(default = "true_fn")]
	pub allow: bool,

	/// Selects which locally created rooms use end-to-end encryption by
	/// default.
	///
	/// "all" encrypts every created room, while "invite" encrypts rooms using
	/// the `private_chat` or `trusted_private_chat` preset. The explicit "none"
	/// value and all other values have no effect.
	///
	/// reloadable: yes
	/// default: "none"
	/// legacy: encryption_enabled_by_default_for_room_type
	#[serde(default)]
	pub enabled_by_default_for_room_type: Option<String>,

	/// Limits one-time keys per device across all algorithms.
	///
	/// The default allows 256 keys; there is no known reason for an
	/// administrator to change it.
	///
	/// reloadable: yes
	/// default: 256
	/// legacy: one_time_key_limit
	#[serde(default = "default_one_time_key_limit")]
	pub one_time_key_limit: usize,

	/// Excludes unencrypted rooms when selecting common-room recipients of
	/// device-list updates.
	///
	/// Enabling this can improve performance on very large servers but may
	/// violate the specification and client expectations.
	///
	/// reloadable: yes
	/// legacy: device_key_update_encrypted_rooms_only
	#[serde(default)]
	pub device_key_update_encrypted_rooms_only: bool,

	/// Answers other servers' device and key requests only for local users
	/// who share a room with the requesting server.
	///
	/// It applies to the federation device list, key query and one-time key
	/// claim endpoints. A user shares a room with a server when one of that
	/// server's users is joined or invited to a room the user is joined or
	/// invited to, or invited the user; in a room the user is only invited to,
	/// other servers' members count only while a local user is joined there.
	/// Any other user is answered exactly as an account that does not exist
	/// is; a server can still reach a user's keys by inviting the user first.
	///
	/// It is off by default because it also withholds keys clients ask for
	/// before any room is shared: some clients query them when starting an
	/// encrypted direct chat, or when sharing room history with a user they
	/// are about to invite. A server whose users have all left the rooms it
	/// shared with a user can no longer refresh that user's devices either.
	/// It has no effect while `federation.enable` is off.
	///
	/// reloadable: yes
	/// default: false
	#[serde(default)]
	pub limit_inbound_federation_key_queries_to_shared_rooms: bool,

	#[expect(clippy::doc_link_with_quotes)]
	/// Lists local accounts whose cross-signing keys nobody can replace.
	///
	/// For each full user ID listed, the server refuses any upload that would
	/// change a stored master, self-signing or user-signing key, and any
	/// approval of a cross-signing reset. The account's password, an
	/// appservice's access and an admin's approval do not override this.
	/// First-time setup and verifying new devices still work.
	///
	/// A user who loses their recovery key stays without a way to reset their
	/// identity until the operator removes the ID from this list and reloads
	/// the configuration. Key backups and secret storage are not protected: a
	/// client may delete both before its reset is refused, and recovery is
	/// then lost while the identity remains.
	///
	/// An ID of another server is an error. A misspelt name is not detected
	/// and protects nobody.
	///
	/// reloadable: yes
	/// example: ["@alice:example.com"]
	///
	/// default: []
	#[serde(default)]
	pub cross_signing_protected_users: Vec<OwnedUserId>,
}

impl Default for Encryption {
	fn default() -> Self {
		Self {
			allow: true_fn(),
			enabled_by_default_for_room_type: Default::default(),
			one_time_key_limit: default_one_time_key_limit(),
			device_key_update_encrypted_rooms_only: Default::default(),
			limit_inbound_federation_key_queries_to_shared_rooms: Default::default(),
			cross_signing_protected_users: Default::default(),
		}
	}
}

impl Encryption {
	/// Whether this server encrypts every room created with `preset`, whatever
	/// the client asked for.
	///
	/// Room creation and the features advertised to clients both ask this one
	/// predicate. Rooms are never encrypted this way while encryption is not
	/// allowed.
	#[must_use]
	pub fn forces(&self, preset: &RoomPreset) -> bool {
		let selected = match self.enabled_by_default_for_room_type.as_deref() {
			| Some("all") => true,
			| Some("invite") =>
				matches!(preset, RoomPreset::PrivateChat | RoomPreset::TrustedPrivateChat),
			| _ => false,
		};

		self.allow && selected
	}

	/// Whether the operator protects the user's cross-signing keys from being
	/// replaced.
	///
	/// Anything that replaces a user's stored keys, or approves replacing them,
	/// asks here first.
	#[must_use]
	pub fn protects_cross_signing(&self, user_id: &UserId) -> bool {
		self.cross_signing_protected_users
			.iter()
			.any(|protected| protected == user_id)
	}
}

fn default_one_time_key_limit() -> usize { 256 }
