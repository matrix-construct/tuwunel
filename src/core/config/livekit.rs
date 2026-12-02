//! Configures the native LiveKit transport for MatrixRTC calls.
//!
//! The section holds what the server needs to reach a LiveKit SFU, its
//! WebSocket URL and an API key pair, and which other servers' users may
//! publish on it. The transport is active only when the URL and both keys are
//! set.

use derive_more::Debug;
use regex::RegexSet;
use ruma::{ServerName, api::client::rtc::RtcTransport};
use serde::Deserialize;
use smallstr::SmallString;
use tuwunel_macros::config_example_generator;

use crate::{implement, redacted_debug};

// Budgets for typical values: a WebSocket URL of a few dozen bytes, and the
// 15-byte key and 43-byte secret that `livekit-server generate-keys` prints.
type WebSocketUrl = SmallString<[u8; 48]>;
type ApiKey = SmallString<[u8; 16]>;
type ApiSecret = SmallString<[u8; 48]>;

/// LiveKit calls (MSC4195)
///
/// Issues LiveKit access tokens for MatrixRTC calls (Element Call and other
/// MSC4195 clients) from this server, so a LiveKit SFU needs no separate
/// lk-jwt-service. Clients ask this server for a token, and the server
/// creates the call's LiveKit room before answering. LiveKit learns neither
/// Matrix room IDs nor user IDs: room names and participant identities are
/// hashes.
///
/// Set all three of `url`, `api_key` and `api_secret`; with none of them set
/// the native transport is off. The key pair must be one listed in LiveKit's
/// `keys` setting.
///
/// Minimal example:
///
/// ```toml
///     [global.livekit]
///     url = "wss://livekit.example.com"
///     api_key = "APIb3c1e9f07d"
///     api_secret = "replace-with-the-livekit-api-secret"
/// ```
///
/// Then point LiveKit's webhook at this server. Without it, a user who left
/// or was banned from a room can rejoin its call for up to an hour with a
/// token issued before, and a delegated leave waits for the next poll. In
/// LiveKit's configuration, set `webhook.api_key` to this `api_key` and list
/// this server's `/_tuwunel/livekit/webhook` URL in `webhook.urls`:
///
/// ```yaml
///     webhook:
///       api_key: APIb3c1e9f07d
///       urls:
///         - https://matrix.example.com/_tuwunel/livekit/webhook
/// ```
///
/// Tips:
/// - Startup refuses a section that sets anything, a nonempty
///   `remote_publish_servers` included, without all three of `url`, `api_key`
///   and `api_secret`.
/// - Startup also refuses a `url` that is not `ws://` or `wss://` or that
///   carries a user name or password.
/// - Users of other servers can join calls on this SFU but cannot send audio
///   or video through it unless `remote_publish_servers` matches their server.
/// - Changes to `url`, `api_key` and `api_secret` take a restart; a reload
///   that changes any of them is refused.
#[derive(Clone, Debug, Default, Deserialize)]
#[config_example_generator(
	filename = "tuwunel-example.toml",
	section = "global.livekit"
)]
pub struct Livekit {
	/// WebSocket URL of the LiveKit SFU, as clients reach it.
	///
	/// Clients receive it as the `m.livekit` transport, and a token request
	/// naming any other URL is refused; the comparison is exact. The server
	/// calls LiveKit's API at the same address over HTTP: `wss` becomes
	/// `https` and `ws` becomes `http`, keeping any path. Unset by default; an
	/// empty value is the same as unset.
	///
	/// reloadable: no
	/// example: "wss://livekit.example.com"
	pub url: Option<WebSocketUrl>,

	/// API key that names this server as the issuer of its LiveKit tokens.
	///
	/// It must be a key in LiveKit's `keys` setting. Unset by default; an
	/// empty value is the same as unset.
	///
	/// reloadable: no
	/// example: "APIb3c1e9f07d"
	pub api_key: Option<ApiKey>,

	/// API secret paired with `api_key` in LiveKit's `keys` setting.
	///
	/// It signs every token this server issues, so keep it private. Unset by
	/// default; an empty value is the same as unset.
	///
	/// display: sensitive
	/// reloadable: no
	#[debug("{}", redacted_debug!(api_secret))]
	pub api_secret: Option<ApiSecret>,

	/// Servers whose users may publish audio and video on this SFU, as regular
	/// expressions matched against server names.
	///
	/// This server's own users can always publish. Other servers' users can
	/// receive media, but can publish only when their server name matches one
	/// of these expressions (MSC4595). The list is empty by default because
	/// another server can create users at will, and any of them joined to a
	/// room this server is in could otherwise send media through the SFU at
	/// this server's expense. `'.*'` matches every server.
	///
	/// Callers from a server with no SFU of its own then see and hear calls
	/// here without being seen or heard. The list governs the tokens this
	/// server issues, from the next request on: a token issued earlier keeps
	/// its grant, and another token service on the same SFU applies its own
	/// policy.
	///
	/// reloadable: yes
	/// example: ['^example\.com$', '^([^.]+\.)+example\.org$']
	///
	/// default: []
	#[serde(default, with = "serde_regex")]
	pub remote_publish_servers: RegexSet,
}

/// Whether the URL, API key and API secret are all set and not empty.
///
/// Every site that serves or advertises the native transport asks this one
/// predicate. A build without LiveKit support refuses any of the three at
/// startup, so once the configuration has passed that check, a true answer
/// also means the support is compiled in.
#[implement(Livekit)]
#[inline]
#[must_use]
pub fn is_enabled(&self) -> bool { self.enabled().is_some() }

/// The transport advertising this SFU to clients, when the section is set.
///
/// It carries the configured `url` alone, with no `livekit_service_url`, so a
/// client asks this server for its token.
#[implement(Livekit)]
#[must_use]
pub fn transport(&self) -> Option<RtcTransport> {
	self.enabled()
		.map(|(url, ..)| RtcTransport::livekit(url.to_owned()))
}

/// Whether users of another server may publish audio and video on this SFU.
///
/// MSC4595 leaves the choice to this server, which grants it only to users of
/// a server `remote_publish_servers` matches.
#[implement(Livekit)]
#[inline]
#[must_use]
pub fn remote_can_publish(&self, server_name: &ServerName) -> bool {
	self.remote_publish_servers
		.is_match(server_name.as_str())
}

/// Whether a configured transport sends clients here for another SFU's token.
///
/// A LiveKit entry with a `url` and no `livekit_service_url` makes a client
/// ask this server for its token, and native LiveKit issues tokens for its own
/// `url` alone, so such an entry naming another URL leaves its calls without a
/// token. An entry carrying a service URL is that service's to answer.
#[implement(Livekit)]
#[expect(deprecated)]
pub(super) fn misdirects(&self, transport: &RtcTransport) -> bool {
	let url = match transport {
		| RtcTransport::LiveKit(livekit) if livekit.service_url.is_none() =>
			Some(livekit.url.as_str()),
		| RtcTransport::LegacyLiveKit(livekit) if livekit.service_url.is_none() =>
			livekit.url.as_deref(),
		| _ => None,
	};

	self.enabled()
		.zip(url)
		.is_some_and(|((own, ..), url)| url != own)
}

/// Borrows the URL, API key and API secret when all three are set.
///
/// An empty value counts as unset. Startup refuses a section with only some
/// of them set, so a running server has all three or none.
#[implement(Livekit)]
#[must_use]
pub fn enabled(&self) -> Option<(&str, &str, &str)> {
	let [url, api_key, api_secret] = self.settings();

	Some((url?, api_key?, api_secret?))
}

/// Borrows the URL, API key and API secret, in that order.
///
/// Missing and empty settings both yield `None`.
#[implement(Livekit)]
pub(super) fn settings(&self) -> [Option<&str>; 3] {
	[self.url.as_deref(), self.api_key.as_deref(), self.api_secret.as_deref()]
		.map(|setting| setting.filter(|value| !value.is_empty()))
}
