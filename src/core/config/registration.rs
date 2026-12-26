//! Configures account registration and initial user setup.
//!
//! Registration tokens and shared secrets control separate account-creation
//! paths. New-user defaults and guest policy govern initial account
//! behavior.

use serde::Deserialize;
use tuwunel_macros::config_example_generator;

use super::{OwnedRoomOrAliasId, PathBuf, RegexSet, true_fn};

/// Account registration
///
/// Controls who may create an ordinary account through `/register` or the
/// built-in OIDC login page, and how new accounts are set up. Off by
/// default. Terms users must accept live in
/// `[global.registration_terms.<ID>]`, and email verification in
/// `[global.smtp]`.
///
/// With `enable`, startup also requires a registration token (`token` or
/// `token_file`) or a required email stage
/// (`smtp.require_email_for_registration` with `smtp.connection_uri`).
/// Without one the server refuses to start unless
/// `yes_i_am_very_very_sure_i_want_an_open_registration_server_prone_to_abuse`
/// is true, which startup warns about.
///
/// Minimal example (token-gated):
///
/// ```toml
///     [global.registration]
///     enable = true
///     token_file = "/etc/tuwunel/.reg_token"
/// ```
///
/// Tips:
/// - Startup refuses an empty `token` and an empty or unreadable
///   `token_file`; both may be set. Tokens from `!admin token issue` also
///   work at registration but do not satisfy the startup check.
/// - Password registration also needs `authentication.login.with_password`.
///   Identity providers (their `registration` key), `jwt.register_user` and
///   LDAP create accounts without `enable`, and `shared_secret` enables
///   `/_synapse/admin/v1/register` independently of it.
#[expect(rustdoc::broken_intra_doc_links, rustdoc::bare_urls)]
// No Debug: secrets are reachable from this section.
#[derive(Clone, Deserialize)]
#[config_example_generator(
	filename = "tuwunel-example.toml",
	section = "global.registration",
	group = "true",
	ignore = "guests"
)]
pub struct Registration {
	/// Appends text to a new user's display name at registration, separated by
	/// a space.
	///
	/// Conduit used a lightning-bolt emoji for this suffix. Set to an empty
	/// string to disable it. It is left out when the name leaves no room for
	/// it under the 256-character display name limit.
	///
	/// reloadable: yes
	/// default: "💕"
	/// legacy: new_user_displayname_suffix
	#[serde(default = "default_displayname_suffix")]
	pub displayname_suffix: String,

	/// Enables ordinary new account registration.
	///
	/// When false, ordinary registration is disabled; appservice registration
	/// is exempt from this switch. Without a configured token, registration
	/// without a second step requires
	/// `registration.yes_i_am_very_very_sure_i_want_an_open_registration_server_prone_to_abuse`
	/// to be true. For token-only registration, configure `registration.token`
	/// or `registration.token_file`. Ordinary registration also requires
	/// `authentication.login.with_password`.
	///
	/// reloadable: yes
	/// legacy: allow_registration
	#[serde(default)]
	pub enable: bool,

	/// Opens registration to anyone without restrictions.
	///
	/// This makes the server vulnerable to abuse.
	///
	/// reloadable: yes
	/// legacy: yes_i_am_very_very_sure_i_want_an_open_registration_server_prone_to_abuse
	#[serde(default)]
	pub yes_i_am_very_very_sure_i_want_an_open_registration_server_prone_to_abuse: bool,

	/// Requires new users to supply this static token when creating an
	/// account.
	///
	/// Configure this value or use `registration.token_file`. If unset while
	/// `registration.enable` is true, unrestricted registration requires
	/// `registration.yes_i_am_very_very_sure_i_want_an_open_registration_server_prone_to_abuse`
	/// to be true.
	///
	/// Use 1 to 64 letters, digits and `.`, `_`, `~` or `-`. Clients need not
	/// accept another token, so startup warns about one.
	///
	/// reloadable: yes
	/// example: "o.uCtes4HPf0Vu~F20jQeeWE7"
	///
	/// display: sensitive
	/// legacy: registration_token
	pub token: Option<String>,

	/// Reads additional registration tokens from a file.
	///
	/// Separate multiple tokens with whitespace. The file must be nonempty and
	/// accessible to the server.
	///
	/// While the file yields no token, registration still asks for one and
	/// accepts only `registration.token` or a token issued by an administrator.
	/// Consent to open registration does not lift this. Put a token in the file
	/// or remove this setting.
	///
	/// reloadable: yes
	/// example: "/etc/tuwunel/.reg_token"
	/// legacy: registration_token_file
	pub token_file: Option<PathBuf>,

	/// Enables out-of-band account creation with a pre-shared secret.
	///
	/// The Synapse-style `/_synapse/admin/v1/register` endpoint requires a
	/// build with `synapse_admin` and is not routed when MAS delegation is
	/// active. Configure this value or `registration.shared_secret_file`;
	/// requests authenticate with HMAC-SHA1 keyed by the resolved secret and
	/// bypass UIAA. The file takes precedence when successfully read. Use a
	/// high-entropy secret of at least 32 bytes and protect it like a server
	/// admin's access token.
	///
	/// reloadable: yes
	/// example: "kZ2hN5pQ8wXyL4mR7tBfCgJxV3aD6sE1u"
	///
	/// display: sensitive
	/// legacy: registration_shared_secret
	pub shared_secret: Option<String>,

	/// Reads the registration shared secret from a file.
	///
	/// This takes precedence over `registration.shared_secret` and falls back
	/// to it only when the file cannot be read. Surrounding whitespace is
	/// trimmed, so a trailing newline is not part of the secret. A present but
	/// blank file resolves to no secret without falling back.
	///
	/// reloadable: yes
	/// example: "/etc/tuwunel/.reg_shared_secret"
	/// legacy: registration_shared_secret_file
	pub shared_secret_file: Option<PathBuf>,

	#[expect(clippy::doc_link_with_quotes)]
	/// Lists room IDs or aliases that eligible newly registered users
	/// automatically join.
	///
	/// The server must already participate in each room, and the user must
	/// satisfy its normal join authorization rules, including for restricted
	/// rooms. Rooms are processed in configured order, so an earlier join can
	/// satisfy a later room's membership requirement. Appservice registrations
	/// are excluded; guests require `registration.guests.allow_auto_join_rooms`.
	/// Failed joins are logged without failing registration.
	///
	/// reloadable: yes
	/// example: ["#tuwunel:tuwunel.love",
	/// "!N8unjEIwmEJYneu9sq0dHB5ZvxckhwF6xPZQ8nEkQgg"]
	///
	/// default: []
	/// legacy: auto_join_rooms
	#[serde(default = "Vec::new")]
	pub auto_join_rooms: Vec<OwnedRoomOrAliasId>,

	/// Forbids usernames matching listed patterns.
	///
	/// Use regular expressions or plain words for containment matches, as in
	/// the example. Checks run during username-availability requests and
	/// registration, with startup warnings for existing local users whose
	/// names match.
	///
	/// reloadable: yes
	/// example: ["administrator", "b[a4]dusernam[3e]", "badphrase"]
	///
	/// default: []
	/// legacy: forbidden_usernames
	#[serde(default, with = "serde_regex")]
	pub forbidden_usernames: RegexSet,

	/// Grants admin privileges during eligible registration by joining the
	/// user to the admin room.
	///
	/// The registering user must be neither a guest nor an appservice user,
	/// and the registration caller must permit the first-user grant. The admin
	/// room must exist and have exactly one joined member, normally the server
	/// user; an empty admin room does not qualify.
	///
	/// reloadable: yes
	/// default: true
	/// legacy: grant_admin_to_first_user
	#[serde(default = "true_fn")]
	pub grant_admin_to_first_user: bool,

	/// Settings for registration guests.
	///
	/// display: section
	#[serde(default)]
	pub guests: Guests,
}

/// Guest accounts
///
/// Guests are password-less accounts with a generated user ID that a client
/// can create without credentials. Off by default.
///
/// Tips:
/// - Guest registration also requires `registration.enable`, then skips
///   interactive auth (token, email and terms stages), so enabling it on a
///   token-gated server lets anyone create guest accounts.
/// - New guests are announced in the admin room only with
///   `admin.room.log_guest_registrations`.
#[expect(rustdoc::broken_intra_doc_links, rustdoc::bare_urls)]
#[derive(Clone, Copy, Debug, Deserialize, Default)]
#[config_example_generator(
	filename = "tuwunel-example.toml",
	section = "global.registration.guests",
	group = "true"
)]
pub struct Guests {
	/// Allows registrations with user type "guest".
	///
	/// reloadable: yes
	/// legacy: allow_guest_registration
	#[serde(default)]
	pub enable: bool,

	/// Allows guest users to automatically join rooms listed in
	/// `registration.auto_join_rooms`.
	///
	/// reloadable: yes
	/// legacy: allow_guests_auto_join_rooms
	#[serde(default)]
	pub allow_auto_join_rooms: bool,
}

impl Registration {
	/// Whether a registration token is configured, inline or through a file.
	///
	/// The file is not read, so one that is missing or holds no token counts too.
	#[inline]
	#[must_use]
	pub fn has_token_source(&self) -> bool { self.token.is_some() || self.token_file.is_some() }
}

impl Default for Registration {
	fn default() -> Self {
		Self {
			displayname_suffix: default_displayname_suffix(),
			enable: Default::default(),
			yes_i_am_very_very_sure_i_want_an_open_registration_server_prone_to_abuse:
				Default::default(),
			token: None,
			token_file: None,
			shared_secret: None,
			shared_secret_file: None,
			auto_join_rooms: Vec::new(),
			forbidden_usernames: Default::default(),
			grant_admin_to_first_user: true_fn(),
			guests: Guests::default(),
		}
	}
}

fn default_displayname_suffix() -> String { "💕".to_owned() }
