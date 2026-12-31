//! Configures account authentication and session lifetimes.
//!
//! Login, OIDC, password hashing, and refresh-token policy have dedicated
//! settings. The integration secret authenticates MAS provisioning calls;
//! the emergency password grants access to the server bot account.

use serde::Deserialize;
use tuwunel_macros::{config_example_generator, implement};

use super::true_fn;
use crate::utils::url::redirect_allowlisted;

/// Largest margin, in seconds, by which the minimum idle lifetime of a refresh
/// token exceeds the access-token lifetime.
///
/// Three days covers a client closed over a weekend, where the access token
/// itself lasts that long.
const MAX_REFRESH_MARGIN: u64 = 60 * 60 * 24 * 3;

/// Authentication and sessions
///
/// Server-wide credentials and token lifetimes, plus the sub-sections that
/// decide how users sign in: `[global.authentication.login]` (accepted login
/// methods and SSO presentation), `[global.authentication.oidc]` (the
/// built-in OIDC server for next-generation clients),
/// `[global.authentication.argon2]` (password-hash cost) and
/// `[global.authentication.refresh_token]` (refresh-token expiry and reuse).
/// The defaults suit a password-login server. Other sign-in sources have
/// their own sections: `[[global.identity_provider]]`, `[global.jwt]` and
/// `[global.ldap]`.
///
/// Tips:
/// - Startup refuses an `emergency_password` that is empty, `*` or the
///   example value shown below; while `ldap.enable` is true the emergency
///   password is ignored with a warning.
/// - `mas_secret` only authorizes Matrix Authentication Service provisioning
///   calls under `/_synapse/mas/`. Signing in through MAS also needs an
///   `[[global.identity_provider]]` entry with `brand = "MAS"`; startup warns
///   when it is missing.
/// - `access_token_ttl` applies only to sessions holding a refresh token (see
///   `[global.authentication.refresh_token]`) and, under
///   `jwt.expire_access_token`, to JWT logins.
#[expect(rustdoc::broken_intra_doc_links, rustdoc::bare_urls)]
// No Debug: secrets are reachable from this section.
#[derive(Clone, Deserialize)]
#[config_example_generator(
	filename = "tuwunel-example.toml",
	section = "global.authentication",
	group = "true",
	ignore = "argon2 login oidc refresh_token"
)]
pub struct Authentication {
	/// Authenticates Matrix Authentication Service provisioning calls with a
	/// shared secret.
	///
	/// When set, the `/_synapse/mas/*` endpoints accept only requests bearing
	/// this exact secret as their bearer token; when unset, they reject every
	/// request. Use a high-entropy value identical to the secret configured in
	/// MAS.
	///
	/// reloadable: yes
	/// example: "kZ2hN5pQ8wXyL4mR7tBfCgJxV3aD6sE1u"
	///
	/// display: sensitive
	/// legacy: mas_secret
	pub mas_secret: Option<String>,

	/// Sets the OpenID token lifetime in seconds.
	///
	/// These tokens primarily serve Matrix account integrations, such as
	/// Vector Integrations in Element, rather than OIDC or OpenID Connect.
	///
	/// reloadable: yes
	/// default: 3600
	/// legacy: openid_token_ttl
	#[serde(default = "default_openid_token_ttl")]
	pub openid_token_ttl: u64,

	/// Sets the access-token lifetime in seconds.
	///
	/// For clients supporting refresh tokens, the access token supplied at
	/// login is invalidated after this interval, soft-logging out the client
	/// until it refreshes. Under `jwt.expire_access_token`, a JWT login expires
	/// the same way and needs a fresh JWT instead. A refresh does not end the
	/// earlier access token, so this also bounds how long a leaked one works.
	///
	/// reloadable: yes
	/// default: 604800
	/// legacy: access_token_ttl
	#[serde(default = "default_access_token_ttl")]
	pub access_token_ttl: u64,

	/// Allows emergency login to the server bot account, `@conduit` by default.
	///
	/// Use it for troubleshooting such as recovering or recreating the admin
	/// room or inviting yourself back. Other recovery methods are described in
	/// the [admin-room troubleshooting
	/// guide](https://tuwunel.chat/troubleshooting/matrix.html#lost-access-to-admin-room).
	///
	/// Afterward, remove the option and restart the server. The restart logs
	/// out every session of the server bot account. A config reload does not.
	///
	/// example: "F670$2CP@Hw8mG7RY1$%!#Ic7YA"
	///
	/// display: sensitive
	/// legacy: emergency_password
	pub emergency_password: Option<String>,

	/// Synapse's `password_config.pepper`, for accounts imported with their
	/// bcrypt password hashes.
	///
	/// Such a hash is checked with the pepper. A successful check replaces it
	/// with an Argon2id hash, which uses no pepper. The imported hash stays if
	/// the new one cannot be made, or if the password is `*`, contains
	/// characters outside ASCII, or reaches 72 bytes together with the pepper.
	/// Keep this set while any account still has an imported hash, or its owner
	/// may be unable to sign in. A hash made at a bcrypt cost above 16 is never
	/// accepted. Leave this unset if Synapse had no pepper.
	///
	/// reloadable: yes
	///
	/// display: sensitive
	pub imported_bcrypt_pepper: Option<String>,

	/// The `secret` of a Matrix Authentication Service Argon2id password
	/// scheme, for accounts imported with its password hashes.
	///
	/// A hash the import marked with a `keyid` parameter is checked with the
	/// secret. A successful check replaces it with an Argon2id hash, which uses
	/// no secret. The imported hash stays if the new one cannot be made, or if
	/// the password is `*`. Keep this set while any account still has a hash
	/// keyed with it, or its owner may be unable to sign in. Leave this unset if
	/// the scheme had no secret.
	///
	/// reloadable: yes
	///
	/// display: sensitive
	pub imported_argon2_secret: Option<String>,

	/// Sets the fewest characters a password may have when a person chooses it.
	///
	/// Applies when people register, on the built-in sign-up page too, and when
	/// they change or reset their own password. A shorter one is refused with
	/// `M_WEAK_PASSWORD`. Existing passwords keep working. Passwords set by an
	/// administrator, by a bridge or in `emergency_password` are not checked.
	/// Set to 0 to accept any length.
	///
	/// reloadable: yes
	/// default: 8
	#[serde(default = "default_password_min_length")]
	pub password_min_length: usize,

	/// Controls password-hashing memory, passes, and lanes.
	///
	/// display: section
	#[serde(default)]
	pub argon2: Argon2,

	/// Controls supported login methods and provider selection.
	///
	/// display: section
	#[serde(default)]
	pub login: Login,

	/// Controls native OIDC authorization and client registration.
	///
	/// display: section
	#[serde(default)]
	pub oidc: Oidc,

	/// Controls refresh-token expiration and reuse.
	///
	/// display: section
	#[serde(default)]
	pub refresh_token: RefreshToken,
}

/// Password hashing cost
///
/// Sets the Argon2id cost used whenever a password is hashed. Existing hashes
/// keep the cost they were created with until that password is next set, so
/// a change takes effect gradually. The defaults follow the OWASP
/// recommendation.
///
/// Tips:
/// - Startup and reload refuse a combination Argon2 rejects, such as
///   `m_cost` below eight blocks per lane of `p_cost`, and warn when the cost
///   falls below the weakest OWASP pair listed under `m_cost`.
#[expect(rustdoc::broken_intra_doc_links, rustdoc::bare_urls)]
#[derive(Clone, Copy, Debug, Deserialize)]
#[config_example_generator(
	filename = "tuwunel-example.toml",
	section = "global.authentication.argon2",
	group = "true"
)]
pub struct Argon2 {
	/// Sets the Argon2id working-buffer size for hashing a new password, in 1
	/// KiB blocks.
	///
	/// Each concurrent password operation retains roughly this much memory
	/// for its duration, with no concurrency bound. Stored hashes retain their
	/// parameters until the account's password is next set.
	///
	/// Lowering this weakens resistance to parallel cracking hardware unless
	/// `authentication.argon2.t_cost` compensates; equivalent-strength
	/// (`authentication.argon2.m_cost`, `authentication.argon2.t_cost`) pairs
	/// are (47104, 1), (19456, 2), (12288, 3), (9216, 4), and (7168, 5). The
	/// default and these pairs follow the [OWASP Argon2id
	/// recommendation](https://cheatsheetseries.owasp.org/cheatsheets/Password_Storage_Cheat_Sheet.html#argon2id).
	///
	/// reloadable: yes
	/// default: 19456
	/// legacy: argon2_m_cost
	#[serde(default = "default_m_cost")]
	pub m_cost: u32,

	/// Sets the number of Argon2id passes over its working buffer.
	///
	/// Raising this increases CPU cost without changing memory cost. See
	/// `authentication.argon2.m_cost` for equivalent-strength parameter pairs.
	///
	/// reloadable: yes
	/// default: 2
	/// legacy: argon2_t_cost
	#[serde(default = "default_t_cost")]
	pub t_cost: u32,

	/// Sets the number of lanes in an Argon2id working buffer.
	///
	/// Lanes are computed sequentially here, so raising this changes the hash
	/// without adding parallelism. `authentication.argon2.m_cost` must be at
	/// least eight times this value.
	///
	/// reloadable: yes
	/// default: 1
	/// legacy: argon2_p_cost
	#[serde(default = "default_p_cost")]
	pub p_cost: u32,
}

/// Login methods
///
/// Chooses which login types `/_matrix/client/v3/login` advertises and
/// accepts, how long login tokens last, and how clients present single
/// sign-on providers. The defaults accept passwords and login tokens, and let
/// a signed-in session mint a login token for another device.
///
/// Tips:
/// - `with_password = false` also turns off `[global.ldap]` sign-in, which
///   arrives as a password login, and refuses password registration and
///   password changes.
/// - JWT login is switched on by `jwt.enable`, not here; password attempt
///   limits live in `[global.rate_limiting.login]`.
#[expect(rustdoc::broken_intra_doc_links, rustdoc::bare_urls)]
#[derive(Clone, Copy, Debug, Deserialize)]
#[config_example_generator(
	filename = "tuwunel-example.toml",
	section = "global.authentication.login",
	group = "true"
)]
pub struct Login {
	/// Allows an existing session to mint a login token for another client.
	///
	/// This requires interactive authentication and is enabled by default. A
	/// malicious client could use it to spawn additional sessions, so enabling
	/// it has security implications.
	///
	/// reloadable: yes
	/// default: true
	/// legacy: login_via_existing_session
	#[serde(default = "true_fn")]
	pub via_existing_session: bool,

	/// Enables the login-token route to accept tokens.
	///
	/// A legacy single sign-on ends with such a token, so disabling this also
	/// stops clients from being offered single sign-on at `/login`; signing in
	/// through OAuth is unaffected. This differs from
	/// `authentication.login.via_existing_session` and lacks that setting's
	/// security implications: keep this enabled while disabling the other to
	/// prevent clients from commanding token creation without preventing the
	/// server from creating tokens.
	///
	/// reloadable: yes
	/// default: true
	/// legacy: login_via_token
	#[serde(default = "true_fn")]
	pub via_token: bool,

	/// Enables traditional username-and-password login.
	///
	/// Disable this to allow only other mechanisms, such as SSO. Disabling it
	/// also refuses password registration, at `/register` and on the native
	/// OIDC login page, which then offers only the identity providers;
	/// appservice and guest registration are unaffected. Users can no longer
	/// change or reset their own password either, though an administrator still
	/// can reset it.
	///
	/// reloadable: yes
	/// default: true
	/// legacy: login_with_password
	#[serde(default = "true_fn")]
	pub with_password: bool,

	/// Sets the login-token lifetime in milliseconds.
	///
	/// These short-lived tokens serve `m.login.token`, allowing existing
	/// sessions to create new sessions. See
	/// `authentication.login.via_existing_session`. Time a user spends on the
	/// single sign-on confirmation page does not count: the token is issued
	/// when they continue.
	///
	/// reloadable: yes
	/// default: 120000
	/// legacy: login_token_ttl
	#[serde(default = "default_token_ttl")]
	pub token_ttl: u64,

	/// Experimentally replaces the client login provider list with one "Sign
	/// in with single sign-on" button.
	///
	/// The button links to `/_matrix/client/v3/login/sso/redirect`, attempting
	/// every configured provider for the same Matrix user; every authorization
	/// must succeed because providers cannot reliably be skipped. Disabled by
	/// default, it otherwise lets clients list providers so privacy-conscious
	/// users can authorize only their choice. For clients that already show
	/// one button, use the provider configuration's `default` option instead.
	///
	/// reloadable: yes
	/// legacy: single_sso
	#[serde(default)]
	pub single_sso: bool,

	/// Replaces the client login provider list with one button for a custom
	/// provider page.
	///
	/// The "Sign in with single sign-on" button links to
	/// `/_matrix/client/v3/login/sso/redirect`, which the deployment's reverse
	/// proxy must intercept to serve a custom list. Each entry links or
	/// redirects to its configured provider at
	/// `/_matrix/client/v3/login/sso/redirect/<client_id>`. The default false
	/// lets clients generate their provider list or hide SSO options when none
	/// are configured.
	///
	/// reloadable: yes
	/// legacy: sso_custom_providers_page
	#[serde(default)]
	pub sso_custom_providers_page: bool,

	/// Prefers OIDC-aware authentication under
	/// [MSC3824](https://github.com/matrix-org/matrix-spec-proposals/pull/3824).
	///
	/// When clients find `oauth_aware_preferred` true and support that
	/// authentication type, they should present it as the only login or
	/// registration method.
	///
	/// reloadable: yes
	/// legacy: oidc_aware_preferred sso_aware_preferred
	#[serde(default, alias = "sso_aware_preferred")]
	pub oidc_aware_preferred: bool,
}

/// Built-in OIDC server (next-generation login)
///
/// Provides a built-in OAuth 2.0 and OpenID Connect authorization server
/// for clients using next-generation Matrix authentication (MSC2965). It
/// runs only when `well_known.client` is set (it becomes the issuer URL)
/// and at least one `[[global.identity_provider]]` exists or `native_auth`
/// is true; otherwise these keys have no effect. Without `native_auth`,
/// sign-in goes through the default identity provider; with it, a login
/// page offers local accounts alongside the providers.
///
/// Minimal example (local accounts):
///
/// ```toml
///     [global.well_known]
///     client = "https://matrix.example.com"
///
///     [global.authentication.oidc]
///     native_auth = true
/// ```
///
/// Tips:
/// - Whether the OIDC server runs is decided at startup: enabling it on a
///   running server takes a restart.
/// - Startup warns when `registration_access_token` is set (no Matrix client
///   sends one), when `require_client_approval` is false, and when
///   `native_auth` has neither password login nor a provider to offer.
/// - The endpoint throttle needs both `rc_per_second` and `rc_burst_count`
///   above zero; password checks on the built-in login page also count
///   against `[global.rate_limiting.login]`.
#[expect(rustdoc::broken_intra_doc_links, rustdoc::bare_urls)]
// No Debug: secrets are reachable from this section.
#[derive(Clone, Deserialize)]
#[config_example_generator(
	filename = "tuwunel-example.toml",
	section = "global.authentication.oidc",
	group = "true"
)]
pub struct Oidc {
	/// Enables native registration and login on the built-in OIDC provider.
	///
	/// This authenticates next-generation Matrix clients against local
	/// accounts without a third-party `identity_provider`; when false, as by
	/// default, the provider only brokers authentication through a configured
	/// upstream provider. When true, requests selecting no provider receive a
	/// login or registration page and require `well_known.client`; the login
	/// page offers local accounts and configured providers, with one SSO entry
	/// under `authentication.login.single_sso` or
	/// `authentication.login.sso_custom_providers_page`. An explicit `idp_id`
	/// goes directly to its provider. Registration honors
	/// `registration.enable`, the registration token, and root
	/// `registration_terms` exactly as client registration does.
	///
	/// reloadable: yes
	/// default: false
	/// legacy: oidc_native_auth
	#[serde(default)]
	pub native_auth: bool,

	/// Sets how long a browser stays signed in after a password sign-in on the
	/// built-in login page, in seconds.
	///
	/// While it lasts, approving a new device from that browser, as in QR code
	/// login, goes straight to the approval page without asking for the
	/// password again. The lifetime counts from the sign-in and is not extended
	/// by use; a lowered value applies to existing sign-ins at once, a value
	/// above 7776000 (90 days) counts as 90 days, and 0 turns browser sign-in
	/// off. Changing the password, deactivating the account or signing out of
	/// all devices ends it early.
	///
	/// reloadable: yes
	/// default: 2592000
	#[serde(default = "default_browser_session_ttl")]
	pub browser_session_ttl: u64,

	/// Requires OIDC clients to request an
	/// [MSC2967](https://github.com/matrix-org/matrix-spec-proposals/pull/2967)
	/// device scope.
	///
	/// When false, clients omitting `urn:matrix:client:device:<id>` receive a
	/// server-generated device ID echoed in the granted scope. When true,
	/// authorization-code grants without a device scope are rejected,
	/// following the proposal's expectation that clients own their device IDs.
	///
	/// reloadable: yes
	/// default: false
	/// legacy: oidc_require_device_scope
	#[serde(default)]
	pub require_device_scope: bool,

	/// Requires [RFC 7636](https://www.rfc-editor.org/rfc/rfc7636) PKCE with
	/// S256 on OIDC authorization-code grants.
	///
	/// When true, the authorize endpoint rejects requests without
	/// `code_challenge`, as
	/// [MSC2964](https://github.com/matrix-org/matrix-spec-proposals/pull/2964)
	/// mandates for public clients. A supplied challenge must always use S256,
	/// and `plain` is rejected regardless of this setting. Disable only
	/// temporarily for a legacy client unable to send a challenge.
	///
	/// reloadable: yes
	/// default: true
	/// legacy: oidc_require_pkce
	#[serde(default = "true_fn")]
	pub require_pkce: bool,

	/// Rejects OIDC authorization-code grants containing unrecognized scopes
	/// instead of narrowing the grant.
	///
	/// When false, as by default, unknown scope tokens are dropped and the
	/// narrowed `scope` is echoed to the client under [RFC
	/// 6749](https://www.rfc-editor.org/rfc/rfc6749); when true, an unknown
	/// scope is rejected. `openid` and both spellings of the
	/// [MSC2967](https://github.com/matrix-org/matrix-spec-proposals/pull/2967)
	/// device and API scopes are always recognized.
	///
	/// reloadable: yes
	/// default: false
	/// legacy: oidc_strict_scope
	#[serde(default)]
	pub strict_scope: bool,

	/// Requires an initial access token for dynamic OIDC client registration
	/// under [RFC 7591](https://www.rfc-editor.org/rfc/rfc7591).
	///
	/// When set, callers must supply it as an `Authorization: Bearer`
	/// credential; clients that omit it cannot dynamically register for
	/// next-generation login. Leave empty unless every OAuth client is
	/// registered out of band.
	///
	/// display: sensitive
	/// reloadable: yes
	/// default:
	/// legacy: oidc_registration_access_token
	#[serde(default)]
	pub registration_access_token: String,

	/// Lists the hosts and schemes trusted as OIDC client and legacy SSO
	/// redirect targets.
	///
	/// When nonempty, every dynamically registered redirect URI must match or
	/// registration is rejected. An `https` URI matches an entry naming its
	/// host, as does an `http` URI to a loopback host; any other `http` URI
	/// never matches. A URI of any other scheme, such as the private-use
	/// `io.element.android:/` of [RFC
	/// 8252](https://www.rfc-editor.org/rfc/rfc8252), matches an entry naming
	/// its scheme, written with a trailing colon: `["element.io",
	/// "io.element.android:"]` covers web and mobile clients. Matching ignores
	/// case.
	///
	/// The empty default imposes no registration restriction and vouches for
	/// no client, so every sign-in remains subject to
	/// `authentication.oidc.require_client_approval`. Listing an entry vouches
	/// for any responding client: a scheme covers any device app claiming it
	/// under [RFC 8252 section
	/// 8.6](https://www.rfc-editor.org/rfc/rfc8252#section-8.6), and a host
	/// covers every path. An entry without the colon names a host and a scheme
	/// alike, so `io.element.android` alone also trusts an `https` site of that
	/// name, and `element.io` a URI scheme of that spelling. A legacy SSO
	/// sign-in bound for a matching destination also returns there without a
	/// confirmation page.
	///
	/// reloadable: yes
	/// default: []
	/// legacy: oidc_registration_allowed_redirect_hosts
	#[serde(default)]
	pub registration_allowed_redirect_hosts: Vec<String>,

	/// Lists redirect hosts and private-use schemes the operator vouches for,
	/// without restricting registration.
	///
	/// An entry matches a redirect URI by the rules of
	/// `authentication.oidc.registration_allowed_redirect_hosts`. A sign-in
	/// bound for a match skips the approval page that
	/// `authentication.oidc.require_client_approval` shows, and a legacy SSO
	/// sign-in skips its confirmation page. Unlike the registration allowlist,
	/// this list leaves dynamic registration open: a client it does not name
	/// still registers, and its users still see the approval page.
	///
	/// It suits a server that serves a web client of its own, such as Element
	/// Web on the server's own host, and must stay open to every other
	/// client. An entry vouches for whatever responds there, so list only a
	/// host whose every path you control, and only a scheme no other app on a
	/// user's device can claim.
	///
	/// reloadable: yes
	/// default: []
	#[serde(default)]
	pub approved_redirect_hosts: Vec<String>,

	/// Asks users to approve unvetted OIDC clients before issuing
	/// authorization codes.
	///
	/// Dynamic registration is open by default, so anyone can register a
	/// controlled redirect target and send users an authorization link;
	/// without confirmation, one click gives that client an account
	/// authorization code. When true, as by default, unvetted sign-ins first
	/// show an approve/deny page naming the client. A redirect URI matching
	/// `authentication.oidc.registration_allowed_redirect_hosts` or
	/// `authentication.oidc.approved_redirect_hosts` vets its client and
	/// restores prompt-free sign-in. When showing this prompt,
	/// allow enough `authentication.login.token_ttl` for users to read it.
	///
	/// reloadable: yes
	/// default: true
	/// legacy: oidc_require_client_approval
	#[serde(default = "true_fn")]
	pub require_client_approval: bool,

	/// Requires `client_uri` in dynamic registration under [RFC
	/// 7591](https://www.rfc-editor.org/rfc/rfc7591) and
	/// [MSC2966](https://github.com/matrix-org/matrix-spec-proposals/pull/2966).
	///
	/// When false, as by default, it is optional; any supplied URI still
	/// requires HTTPS, a host, and no userinfo, and other request URLs must
	/// share that host or a subdomain. When true, registrations lacking an
	/// HTTPS `client_uri` fail with `invalid_client_metadata`, enforcing the
	/// common-base model for every client.
	///
	/// reloadable: yes
	/// default: false
	/// legacy: oidc_registration_require_client_uri
	#[serde(default)]
	pub registration_require_client_uri: bool,

	/// Sets the per-client-IP token-bucket refill rate for OIDC endpoints in
	/// requests per second.
	///
	/// The throttle is shared across the authorize, token, dynamic-registration
	/// and sign-in endpoints. The default 0 disables it and preserves open
	/// access; raise this with `authentication.oidc.rc_burst_count` to protect
	/// an exposed server. Because the key is client IP, rates that limit brute
	/// force can also affect many users behind one NAT, so size the burst
	/// accordingly.
	///
	/// The device-grant endpoints have a throttle of their own instead, which
	/// is always on: 60 requests from one client IP, then one a second.
	/// Submitting the built-in login form counts against both.
	///
	/// reloadable: yes
	/// default: 0
	/// legacy: oidc_rc_per_second
	#[serde(default)]
	pub rc_per_second: u32,

	/// Sets the token-bucket depth for the OIDC endpoint throttle.
	///
	/// This is the requests one client IP can make in a burst before
	/// `authentication.oidc.rc_per_second` governs replenishment. It is
	/// ignored when that refill rate is 0.
	///
	/// reloadable: yes
	/// default: 0
	/// legacy: oidc_rc_burst_count
	#[serde(default)]
	pub rc_burst_count: u32,
}

/// Refresh-token expiry and reuse
///
/// Applies to sessions that hold a refresh token: clients that request one
/// at login or registration, and every client signed in through the built-in
/// OIDC server. By default refresh tokens never expire, and a replay outside
/// the 15-second grace window removes the device. Set `ttl` to expire idle
/// sessions (`idle_only`) or sessions of a fixed age;
/// `authentication.access_token_ttl` sets the access-token lifetime between
/// refreshes.
#[expect(rustdoc::broken_intra_doc_links, rustdoc::bare_urls)]
#[derive(Clone, Copy, Debug, Deserialize)]
#[config_example_generator(
	filename = "tuwunel-example.toml",
	section = "global.authentication.refresh_token",
	group = "true"
)]
pub struct RefreshToken {
	/// Sets the refresh-token lifetime in seconds.
	///
	/// Tokens are rejected after this interval;
	/// `authentication.refresh_token.idle_only` determines whether the
	/// deadline slides with use or stays fixed at issuance. The default 0
	/// disables refresh-token expiry entirely.
	///
	/// A client may refresh only once its access token has expired, so an idle
	/// lifetime has to exceed `authentication.access_token_ttl`. Twice as long
	/// is always enough: 1209600, or 14 days, beside the default access token.
	/// A lifetime too short to keep a session in use alive is raised, with a
	/// warning. To keep a short idle limit, set
	/// `authentication.access_token_ttl` to half of it or less. An idle session
	/// ends between this lifetime less `authentication.access_token_ttl` and
	/// this lifetime after its last use.
	///
	/// With `authentication.refresh_token.idle_only` false the value is used as
	/// written. An access token issued before the deadline can still work until
	/// it expires, up to `authentication.access_token_ttl` after it.
	///
	/// reloadable: yes
	/// default: 0
	/// legacy: refresh_token_ttl
	#[serde(default)]
	pub ttl: u64,

	/// Uses the refresh-token lifetime as an idle timeout instead of an
	/// absolute session lifetime.
	///
	/// With a nonzero `authentication.refresh_token.ttl`, true, the default,
	/// resets the deadline to now plus that lifetime after each successful
	/// rotation; false retains an existing deadline rather than extending it. A
	/// successful grace replay retains its current successor and does not
	/// reset that successor's deadline. A zero TTL issues replacement tokens
	/// without expiry.
	///
	/// reloadable: yes
	/// default: true
	/// legacy: refresh_token_idle_only
	#[serde(default = "true_fn")]
	pub idle_only: bool,

	/// Removes the device on refresh-token expiry.
	///
	/// Expiry takes effect when the client next presents the expired refresh
	/// token. When false, as by default, that removes only the refresh token,
	/// so the client can retain E2EE keys and local state and reauthenticate on
	/// the same device. When true, it also invalidates the access token and
	/// deletes the device record; the next session uses a new device and
	/// cannot recover E2EE history from local state alone, trading usability
	/// for the [CWE-613](https://cwe.mitre.org/data/definitions/613.html)
	/// guarantee. Tokens issued with zero TTL do not expire, and changing the
	/// current TTL does not remove an already stored expiry.
	///
	/// An expired token sent to `POST /_matrix/client/v3/refresh` is refused
	/// with `M_UNKNOWN_TOKEN`. The error carries `soft_logout: true` only when
	/// the device is kept, and a client reads that as permission to log in
	/// again on the same device. The OAuth token endpoint answers
	/// `400 invalid_grant` under either setting and sends no `soft_logout`
	/// field.
	///
	/// reloadable: yes
	/// default: false
	/// legacy: refresh_token_hard_logout
	#[serde(default)]
	pub hard_logout: bool,

	/// Sets the grace window in seconds for a benign refresh-token double
	/// submission.
	///
	/// After rotation, the spent token is retained for one generation; within
	/// a nonzero window, a replay can issue a fresh access token while
	/// retaining its current, resolvable, unexpired successor. An expired
	/// successor triggers the configured expiry logout, while an unresolvable
	/// successor is refused without changes.
	///
	/// A token classified as spent outside grace on arrival is rejected, with
	/// device revocation only when `authentication.refresh_token.reuse_revoke`
	/// is enabled; zero disables grace. A request current on arrival but spent
	/// while waiting for the device lock can instead be refused without
	/// revocation, including at zero grace.
	///
	/// reloadable: yes
	/// default: 15
	/// legacy: refresh_token_reuse_grace
	#[serde(default = "default_reuse_grace")]
	pub reuse_grace: u64,

	/// Revokes the device when refresh-token reuse is detected.
	///
	/// When true, as by default, reuse detected outside
	/// `authentication.refresh_token.reuse_grace` on arrival removes the
	/// device under the
	/// [RFC 6819](https://www.rfc-editor.org/rfc/rfc6819) compromised-session
	/// model. When false, the replayed request is rejected but the device
	/// remains intact, a less restrictive behavior operators using another
	/// OAuth client may prefer.
	///
	/// reloadable: yes
	/// default: true
	/// legacy: refresh_token_reuse_revoke
	#[serde(default = "true_fn")]
	pub reuse_revoke: bool,
}

impl Default for Authentication {
	fn default() -> Self {
		Self {
			mas_secret: None,
			openid_token_ttl: default_openid_token_ttl(),
			access_token_ttl: default_access_token_ttl(),
			emergency_password: None,
			imported_bcrypt_pepper: None,
			imported_argon2_secret: None,
			password_min_length: default_password_min_length(),
			argon2: Argon2::default(),
			login: Login::default(),
			oidc: Oidc::default(),
			refresh_token: RefreshToken::default(),
		}
	}
}

impl Default for Argon2 {
	fn default() -> Self {
		Self {
			m_cost: default_m_cost(),
			t_cost: default_t_cost(),
			p_cost: default_p_cost(),
		}
	}
}

impl Default for Login {
	fn default() -> Self {
		Self {
			via_existing_session: true_fn(),
			via_token: true_fn(),
			with_password: true_fn(),
			token_ttl: default_token_ttl(),
			single_sso: Default::default(),
			sso_custom_providers_page: Default::default(),
			oidc_aware_preferred: Default::default(),
		}
	}
}

impl Default for Oidc {
	fn default() -> Self {
		Self {
			native_auth: Default::default(),
			browser_session_ttl: default_browser_session_ttl(),
			require_device_scope: Default::default(),
			require_pkce: true_fn(),
			strict_scope: Default::default(),
			registration_access_token: Default::default(),
			registration_allowed_redirect_hosts: Default::default(),
			approved_redirect_hosts: Default::default(),
			require_client_approval: true_fn(),
			registration_require_client_uri: Default::default(),
			rc_per_second: Default::default(),
			rc_burst_count: Default::default(),
		}
	}
}

impl Default for RefreshToken {
	fn default() -> Self {
		Self {
			ttl: Default::default(),
			idle_only: true_fn(),
			hard_logout: Default::default(),
			reuse_grace: default_reuse_grace(),
			reuse_revoke: true_fn(),
		}
	}
}

fn default_openid_token_ttl() -> u64 { 60 * 60 }

fn default_access_token_ttl() -> u64 { 604_800 }

fn default_password_min_length() -> usize { 8 }

fn default_browser_session_ttl() -> u64 { 60 * 60 * 24 * 30 }

fn default_m_cost() -> u32 { 19 * 1024 }

fn default_t_cost() -> u32 { 2 }

fn default_p_cost() -> u32 { 1 }

fn default_token_ttl() -> u64 { 2 * 60 * 1000 }

fn default_reuse_grace() -> u64 { 15 }

/// The refresh-token lifetime in force, in seconds; zero never expires.
///
/// A client may present its refresh token only once its access token has
/// expired, so an idle lifetime is raised to outlast that by a margin: the
/// access-token lifetime again, up to three days. An absolute lifetime is used
/// as configured.
#[implement(Authentication)]
#[must_use]
pub fn refresh_token_ttl(&self) -> u64 {
	let RefreshToken { ttl, idle_only, .. } = self.refresh_token;
	let margin = self.access_token_ttl.min(MAX_REFRESH_MARGIN);
	let minimum = self.access_token_ttl.saturating_add(margin);

	if ttl == 0 || !idle_only { ttl } else { ttl.max(minimum) }
}

impl Oidc {
	/// Whether the operator vouches for a sign-in bound for `redirect_uri`.
	///
	/// A match in `approved_redirect_hosts` or in
	/// `registration_allowed_redirect_hosts` vouches for it.
	#[must_use]
	pub fn vouches_for(&self, redirect_uri: &str) -> bool {
		[&self.approved_redirect_hosts, &self.registration_allowed_redirect_hosts]
			.into_iter()
			.any(|allowed| redirect_allowlisted(allowed, redirect_uri))
	}

	/// Whether dynamic registration admits a client with these redirect URIs.
	///
	/// Only a nonempty `registration_allowed_redirect_hosts` restricts it, to
	/// clients whose every redirect URI it names.
	#[must_use]
	pub fn registration_admits<'a, I>(&self, redirect_uris: I) -> bool
	where
		I: IntoIterator<Item = &'a String>,
	{
		let allowed = &self.registration_allowed_redirect_hosts;

		allowed.is_empty()
			|| redirect_uris
				.into_iter()
				.all(|uri| redirect_allowlisted(allowed, uri))
	}
}

#[cfg(test)]
mod tests {
	use super::Oidc;

	fn oidc(approved: &[&str], registration: &[&str]) -> Oidc {
		let list = |hosts: &[&str]| {
			hosts
				.iter()
				.copied()
				.map(ToOwned::to_owned)
				.collect()
		};

		Oidc {
			approved_redirect_hosts: list(approved),
			registration_allowed_redirect_hosts: list(registration),
			..Default::default()
		}
	}

	fn uris(uris: &[&str]) -> Vec<String> {
		uris.iter()
			.copied()
			.map(ToOwned::to_owned)
			.collect()
	}

	#[test]
	fn approved_hosts_vouch_without_restricting_registration() {
		let config = oidc(&["chat.example", "org.example.app:"], &[]);

		assert!(config.vouches_for("https://chat.example/?no_universal_links=true"));
		assert!(config.vouches_for("org.example.app:/callback"));
		assert!(!config.vouches_for("https://other.example/callback"));
		assert!(!config.vouches_for("http://chat.example/callback"));
		assert!(config.registration_admits(&uris(&["https://other.example/callback"])));
		assert!(config.registration_admits(&uris(&["io.example.unlisted:/callback"])));
	}

	#[test]
	fn approved_hosts_do_not_widen_a_registration_allowlist() {
		let config = oidc(&["chat.example"], &["client.example"]);

		assert!(config.vouches_for("https://chat.example/"));
		assert!(config.vouches_for("https://client.example/callback"));
		assert!(config.registration_admits(&uris(&["https://client.example/callback"])));
		assert!(!config.registration_admits(&uris(&["https://chat.example/"])));
		assert!(!config.registration_admits(&uris(&[
			"https://client.example/callback",
			"https://chat.example/",
		])));
	}

	#[test]
	fn nothing_is_vouched_for_by_default() {
		let config = Oidc::default();

		assert!(!config.vouches_for("https://chat.example/"));
		assert!(config.registration_admits(&uris(&["https://chat.example/"])));
	}
}
