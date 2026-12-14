//! Configures the HTTP antispam receivers asked before a user's actions.
//!
//! A receiver is any program answering the `synapse-http-antispam` contract.
//! Its keys sit directly under its entry or inside one brand table, and every
//! entry resolves at load into a [`Receiver`] that carries its callback prefix,
//! callbacks and credential, so nothing past this module knows about brands.

use std::{
	borrow::Cow,
	collections::BTreeMap,
	fmt,
	fs::read_to_string,
	iter::from_fn,
	path::{Path, PathBuf},
};

use derive_more::Debug;
use ruma::{OwnedRoomId, RoomId};
use serde::{
	Deserialize, Deserializer,
	de::{self, DeserializeSeed, Error as _, MapAccess},
};
use serde_json::Value as JsonValue;
use smallstr::SmallString;
use smallvec::SmallVec;
use tuwunel_macros::config_example_generator;
use url::Url;

use crate::{implement, redacted_debug};

/// Antispam receivers by ID, the operator's own name for each.
///
/// The map's order is the order receivers are asked in.
pub type Receivers = BTreeMap<Id, Receiver>;

/// A receiver's ID, a short name chosen by the operator.
pub type Id = SmallString<[u8; 16]>;

/// A receiver's callbacks as written, usually one or two.
pub type Callbacks = SmallVec<[Callback; 2]>;

/// A callback's URL: a host, the callback path and the callback's name.
pub type CallbackUrl = SmallString<[u8; 128]>;

/// An error resolving one entry, borrowed when its text is fixed.
type Fault = Cow<'static, str>;

/// One receiver as resolved at load.
///
/// The brand is already applied: the prefix carries the brand's path, the
/// credential its `secret`, and [`Receiver::callbacks`] its default list.
#[derive(Clone, Debug)]
pub struct Receiver {
	/// The URL each callback's name is appended to, when it is not `base_url`
	/// less one trailing `/`.
	pub prefix: Option<String>,

	/// The `base_url` as written.
	pub base_url: String,

	/// The brand table the entry was read through, if any.
	pub brand: Option<Brand>,

	/// The bearer secret, inline; a brand table's `secret` is read as this.
	#[debug("{}", redacted_debug!(authorization))]
	pub authorization: Option<String>,

	/// A file holding the bearer secret, read on every request.
	pub authorization_file: Option<PathBuf>,

	/// The callbacks as written, absent when a brand's default applies.
	pub enabled_callbacks: Option<Callbacks>,

	/// Whether a callback's fault admits the action, by callback.
	pub fail_open: BTreeMap<Callback, bool>,

	/// Seconds to wait for each answer.
	pub timeout: u64,

	/// Whether every join is offered to `accept_make_join`.
	pub check_all_joins: bool,
}

/// A bot whose callback routes are known.
///
/// A brand builds the callback path from the bot's address and supplies the
/// callbacks the bot answers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Brand {
	/// Meowlnir, whose callback path names a management room.
	Meowlnir,

	/// Draupnir, whose callbacks sit under `/api/1/spam_check`.
	Draupnir,
}

/// A callback of the `synapse-http-antispam` module, named as on its routes.
///
/// Every name the module defines loads, so a block ported from Synapse loads
/// unchanged; a name the server has no seat for is never asked.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd)]
#[serde(rename_all = "snake_case")]
pub enum Callback {
	/// A user invites someone.
	UserMayInvite,

	/// A local user joins a room.
	UserMayJoinRoom,

	/// A remote server invites a local user.
	FederatedUserMayInvite,

	/// An event is sent or received.
	CheckEventForSpam,

	/// A local user creates or upgrades a room.
	UserMayCreateRoom,

	/// A local user creates a room alias.
	UserMayCreateRoomAlias,

	/// A local user publishes a room in the directory.
	UserMayPublishRoom,

	/// A user logs in.
	CheckLoginForSpam,

	/// A local user invites a third-party identifier.
	#[serde(rename = "user_may_send_3pid_invite")]
	UserMaySend3pidInvite,

	/// A username is searched for; never asked.
	CheckUsernameForSpam,

	/// A join is vetoed under `check_all_joins`.
	AcceptMakeJoin,
}

/// A receiver setting that loads but does not work as written.
///
/// The load warns about each rather than refusing it, so a block written for
/// another server still loads.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Warning {
	/// A listed callback this server never asks.
	Unasked(Callback),

	/// A callback Draupnir does not route, failing closed: Draupnir answers it
	/// with a 404, so Tuwunel refuses every action that invokes it.
	Unrouted(Callback),
}

/// Antispam receivers
///
/// Before an invite, a join, an event, or a room's creation, alias or
/// publication, Tuwunel asks over HTTP each receiver configured here that
/// enables the action's callback, as the `synapse-http-antispam` module does
/// for Synapse, and refuses the action when one refuses it. Receivers are
/// asked in the order of their IDs, and the first refusal ends the walk. An
/// invite from another server first asks every receiver enabling
/// `federated_user_may_invite`, then, if none refused, every receiver
/// enabling `user_may_invite`. Tuwunel skips the receivers for a local
/// admin's own invites, joins, events and rooms. A config reload applies to
/// the next request.
///
/// - `<ID>`: your name for this receiver, shown in logs and load errors. An
///   ID of `meowlnir` or `draupnir` with its keys directly under it is read
///   as that brand.
///
/// Meowlnir and Draupnir take a brand table, which supplies the callback path
/// and the callbacks to ask. In a brand table `secret` is read as
/// `authorization`, and Meowlnir's `management_room` makes `base_url` the
/// bot's address. Any other receiver takes its keys directly under its ID and
/// lists its `enabled_callbacks`.
///
/// Example:
///
/// ```toml
///     [global.antispam.community.meowlnir]
///     base_url = "http://127.0.0.1:29339"
///     management_room = "!managementroom:example.com"
///     authorization_file = "/run/secrets/meowlnir_antispam"
///
///     [global.antispam.server.draupnir]
///     base_url = "http://localhost:8080"
///     authorization = "secret"
/// ```
///
/// `check_event_for_spam` is asked about each message, state event and
/// delayed event a local user sends, except membership, and each event
/// another server's user sends, received live or by backfill. A state event,
/// a delayed event and a suspended user's message wait for the answer with
/// their room locked, so a slow receiver delays the room's other events too.
/// It is never asked about a redaction or a power event: a change to the
/// room's power levels or join rules, or a ban, kick or unban. A receiver
/// that keeps failing to answer it is skipped for up to a minute at a time,
/// so set a short `timeout` on a receiver that enables it.
///
/// `user_may_create_room` is asked before a room is created or upgraded,
/// `user_may_create_room_alias` before an alias is created, and
/// `user_may_publish_room` before a room is published in the directory. When a
/// receiver refuses to publish a room created public, the room is still
/// created, unlisted.
///
/// `check_login_for_spam` is asked before a login issues an access token,
/// through `/login` or the OIDC token endpoint, with the client's address and
/// user agent; registration is never asked. The invite, join, event, room and
/// login callbacks are asked; any other callback the module defines loads with
/// a warning.
#[derive(Deserialize)]
#[config_example_generator(
	filename = "tuwunel-example.toml",
	section = "global.antispam.<ID>",
	ignore = "management_room check_all_joins secret"
)]
struct Settings {
	/// The receiver's callback prefix; each callback's name is appended to it.
	///
	/// In a brand table, a `base_url` without a path is the bot's address and
	/// the brand's path is appended; one with a path is used as written. A
	/// Meowlnir `management_room` always makes it the bot's address.
	///
	/// reloadable: yes
	/// config-example: "https://antispam.example.com/callbacks"
	#[serde(deserialize_with = "keyed_base_url", default)]
	base_url: Option<String>,

	/// The secret sent as a bearer token with every request.
	///
	/// Set this or `authorization_file`, not both.
	///
	/// display: sensitive
	/// reloadable: yes
	#[serde(deserialize_with = "keyed_authorization", default)]
	authorization: Option<String>,

	/// A file holding the secret, read for every request.
	///
	/// reloadable: yes
	#[serde(deserialize_with = "keyed_authorization_file", default)]
	authorization_file: Option<PathBuf>,

	#[allow(
		clippy::doc_link_with_quotes,
		clippy::allow_attributes,
		reason = "config-example directive emits literal quoted strings, not an intra-doc link"
	)]
	/// The callbacks this receiver answers.
	///
	/// Required unless the receiver has a brand, through a brand table or an
	/// ID named after one; the brand supplies the default.
	///
	/// reloadable: yes
	/// config-example: ["user_may_invite"]
	#[serde(deserialize_with = "keyed_callbacks", default)]
	enabled_callbacks: Option<Callbacks>,

	/// Whether a callback whose receiver cannot answer admits the action.
	///
	/// Joins, events, room creation, aliases, publication and logins fail
	/// open by default; invites and `accept_make_join` fail closed.
	///
	/// reloadable: yes
	/// default: {}
	#[serde(deserialize_with = "keyed_fail_open", default)]
	fail_open: Option<BTreeMap<Callback, bool>>,

	/// Seconds to wait for each answer.
	///
	/// reloadable: yes
	/// default: 10
	#[serde(deserialize_with = "keyed_timeout", default)]
	timeout: Option<u64>,

	/// Meowlnir's management room, whose callback path Tuwunel builds.
	#[serde(deserialize_with = "keyed_management_room", default)]
	management_room: Option<OwnedRoomId>,

	/// Whether every join is offered to Meowlnir's `accept_make_join`.
	#[serde(deserialize_with = "keyed_check_all_joins", default)]
	check_all_joins: Option<bool>,

	/// A brand table's name for `authorization`.
	#[serde(deserialize_with = "keyed_secret_alias", default)]
	secret: Option<String>,
}

/// One entry under `[global.antispam]`, before its brand is resolved.
///
/// Keys written flat land in `settings`; a brand's keys land in its table.
/// An entry uses one of the two shapes, never both.
#[derive(Deserialize)]
struct Entry {
	#[serde(flatten)]
	settings: Settings,

	meowlnir: Option<Settings>,

	draupnir: Option<Settings>,

	/// Every other key; a table here names an unknown brand.
	#[serde(flatten)]
	other: BTreeMap<String, JsonValue>,
}

struct Visitor;

/// Reads one entry and resolves it under its ID.
///
/// Resolving inside the entry's own value keeps a load error at the entry's
/// key, which names the receiver.
struct Seed<'a> {
	id: &'a str,
}

const MEOWLNIR_CALLBACKS: &[Callback] =
	&[Callback::FederatedUserMayInvite, Callback::UserMayJoinRoom];

const DRAUPNIR_CALLBACKS: &[Callback] = &[Callback::UserMayInvite, Callback::UserMayJoinRoom];

/// The callbacks Draupnir routes; it answers any other with a 404.
const DRAUPNIR_ROUTES: &[Callback] =
	&[Callback::UserMayInvite, Callback::UserMayJoinRoom, Callback::CheckEventForSpam];

const DEFAULT_TIMEOUT: u64 = 10;

/// Tables of the module's own settings that name no brand: `async`, which is
/// ignored because every ask here blocks its caller.
const MODULE_TABLES: &[&str] = &["async"];

/// Reads `[global.antispam]`, resolving each entry's brand.
///
/// An entry takes the brand of its one brand table, or else of its ID when
/// the ID names a brand; any other entry is a generic receiver.
///
/// # Errors
///
/// An entry whose shape no brand rule accepts fails, naming its ID and key.
pub fn deserialize<'de, D>(de: D) -> Result<Receivers, D::Error>
where
	D: Deserializer<'de>,
{
	de.deserialize_map(Visitor)
}

impl<'de> de::Visitor<'de> for Visitor {
	type Value = Receivers;

	fn expecting(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
		fmt.write_str("a table of antispam receivers")
	}

	fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
		from_fn(|| next_receiver(&mut map).transpose()).collect()
	}
}

fn next_receiver<'de, A>(map: &mut A) -> Result<Option<(Id, Receiver)>, A::Error>
where
	A: MapAccess<'de>,
{
	map.next_key()?
		.map(|id: Id| {
			let receiver = map.next_value_seed(Seed { id: &id })?;

			Ok((id, receiver))
		})
		.transpose()
}

impl<'de> DeserializeSeed<'de> for Seed<'_> {
	type Value = Receiver;

	fn deserialize<D: Deserializer<'de>>(self, de: D) -> Result<Self::Value, D::Error> {
		let entry = Entry::deserialize(de)?;

		Receiver::resolve(self.id, entry).map_err(D::Error::custom)
	}
}

/// Defines the reader of each setting, which names its key in an error.
///
/// A setting read through the flattened entry loses its key from the error's
/// path, so without it a malformed value would not say where it was written.
macro_rules! readers {
	($($reader:ident: $read:ident($key:literal) -> $type:ty;)*) => {$(
		fn $reader<'de, D>(de: D) -> Result<$type, D::Error>
		where
			D: Deserializer<'de>,
		{
			$read($key, de)
		}
	)*};
}

readers! {
	keyed_base_url: keyed("base_url") -> Option<String>;
	keyed_authorization: keyed_secret("authorization") -> Option<String>;
	keyed_authorization_file: keyed("authorization_file") -> Option<PathBuf>;
	keyed_callbacks: keyed("enabled_callbacks") -> Option<Callbacks>;
	keyed_fail_open: keyed("fail_open") -> Option<BTreeMap<Callback, bool>>;
	keyed_timeout: keyed("timeout") -> Option<u64>;
	keyed_management_room: keyed("management_room") -> Option<OwnedRoomId>;
	keyed_check_all_joins: keyed("check_all_joins") -> Option<bool>;
	keyed_secret_alias: keyed_secret("secret") -> Option<String>;
}

fn keyed<'de, T, D>(key: &str, de: D) -> Result<T, D::Error>
where
	T: Deserialize<'de>,
	D: Deserializer<'de>,
{
	T::deserialize(de).map_err(|error| D::Error::custom(format_args!("{key}: {error}")))
}

// A deserialization error can carry the value it was given, here the secret.
fn keyed_secret<'de, D>(key: &str, de: D) -> Result<Option<String>, D::Error>
where
	D: Deserializer<'de>,
{
	Option::deserialize(de)
		.map_err(|_| D::Error::custom(format_args!("{key}: expected a string")))
}

#[implement(Receiver)]
fn resolve(id: &str, entry: Entry) -> Result<Self, Fault> {
	if let Some(name) = entry.other.iter().find_map(table_name) {
		return Err(format!(
			"{name:?} is not a known brand (meowlnir, draupnir); any other receiver takes its \
			 keys directly under [global.antispam.{id}]"
		)
		.into());
	}

	let Entry { settings: flat, meowlnir, draupnir, .. } = entry;

	let table = match (meowlnir, draupnir) {
		| (Some(_), Some(_)) =>
			return Err("has both a meowlnir and a draupnir table; set one".into()),
		| (Some(settings), None) => Some((Brand::Meowlnir, settings)),
		| (None, Some(settings)) => Some((Brand::Draupnir, settings)),
		| (None, None) => None,
	};

	let beside = flat.written().next();
	let (brand, settings) = match (table, beside) {
		| (Some((brand, _)), Some(key)) =>
			return Err(format!(
				"{key} is beside its {} table; a branded receiver takes its keys inside that \
				 table",
				brand.as_str()
			)
			.into()),
		| (Some((brand, settings)), None) => (Some(brand), settings),
		| (None, _) => (Brand::named(id), flat),
	};

	let base_url = settings.base_url.ok_or("base_url is required")?;
	let prefix = brand_prefix(brand, &base_url, settings.management_room.as_deref())?;
	let authorization = match brand {
		| Some(_) => credential(settings.authorization, settings.secret)?,
		| None => settings.authorization,
	};

	if brand.is_none() && settings.enabled_callbacks.is_none() {
		return Err("enabled_callbacks is required for a receiver without a brand".into());
	}

	Ok(Self {
		prefix,
		base_url,
		brand,
		authorization,
		authorization_file: settings.authorization_file,
		enabled_callbacks: settings.enabled_callbacks,
		fail_open: settings.fail_open.unwrap_or_default(),
		timeout: settings.timeout.unwrap_or(DEFAULT_TIMEOUT),
		check_all_joins: brand == Some(Brand::Meowlnir) && settings.check_all_joins == Some(true),
	})
}

fn table_name<'a>((key, value): (&'a String, &JsonValue)) -> Option<&'a str> {
	let key = key.as_str();

	(value.is_object() && !MODULE_TABLES.contains(&key)).then_some(key)
}

/// The names of the keys written, in declaration order.
#[implement(Settings)]
fn written(&self) -> impl Iterator<Item = &'static str> + use<> {
	[
		("base_url", self.base_url.is_some()),
		("authorization", self.authorization.is_some()),
		("authorization_file", self.authorization_file.is_some()),
		("enabled_callbacks", self.enabled_callbacks.is_some()),
		("fail_open", self.fail_open.is_some()),
		("timeout", self.timeout.is_some()),
		("management_room", self.management_room.is_some()),
		("check_all_joins", self.check_all_joins.is_some()),
		("secret", self.secret.is_some()),
	]
	.into_iter()
	.filter_map(|(key, written)| written.then_some(key))
}

#[implement(Brand)]
fn named(id: &str) -> Option<Self> {
	match id {
		| "meowlnir" => Some(Self::Meowlnir),
		| "draupnir" => Some(Self::Draupnir),
		| _ => None,
	}
}

/// The callback prefix when it differs from `base_url`: the bot's address with
/// the brand's path appended.
///
/// A generic receiver, or a brand whose `base_url` carries a path, uses
/// `base_url` as written. A Meowlnir `management_room` always appends the
/// Meowlnir path, keeping any path in `base_url` as a proxy prefix.
fn brand_prefix(
	brand: Option<Brand>,
	base_url: &str,
	room: Option<&RoomId>,
) -> Result<Option<String>, Fault> {
	let base = trimmed(base_url);
	let Some(brand) = brand else {
		return Ok(None);
	};

	let has_path = has_path(base_url)?;

	match (brand, room) {
		| (Brand::Meowlnir, Some(room)) => Ok(Some(format!("{base}/_meowlnir/antispam/{room}"))),
		| _ if has_path => Ok(None),
		| (Brand::Meowlnir, None) =>
			Err("management_room is required when base_url has no path".into()),
		| (Brand::Draupnir, _) => Ok(Some(format!("{base}/api/1/spam_check"))),
	}
}

fn has_path(base_url: &str) -> Result<bool, Fault> {
	Url::parse(base_url)
		.map(|url| !trimmed(url.path()).is_empty())
		.map_err(|error| format!("base_url is not a URL: {error}").into())
}

fn trimmed(url: &str) -> &str { url.strip_suffix('/').unwrap_or(url) }

/// A brand table's secret, which both `authorization` and `secret` name, so
/// setting both is refused.
fn credential(
	authorization: Option<String>,
	secret: Option<String>,
) -> Result<Option<String>, Fault> {
	match (authorization, secret) {
		| (Some(_), Some(_)) =>
			Err("secret and authorization name the same secret; set one".into()),
		| (authorization, secret) => Ok(authorization.or(secret)),
	}
}

/// Checks what loading leaves open: the URL's form, the credential and the
/// callbacks.
///
/// A secret file is read here, so a missing or empty one fails the load and
/// not the first request. `check_all_joins = true` is refused until Tuwunel
/// checks joins with the veto.
///
/// # Errors
///
/// The first setting that cannot work, named.
#[implement(Receiver)]
pub fn check(&self) -> Result<(), Fault> {
	if self.check_all_joins {
		return Err("check_all_joins = true is not supported; remove it".into());
	}

	check_url(&self.base_url)?;
	self.check_credential()?;

	if self.callbacks().is_empty() {
		return Err("enabled_callbacks is empty; list the callbacks to ask".into());
	}

	Ok(())
}

// The scheme is read as written, since a bare `https:host` parses as a URL too.
fn check_url(base_url: &str) -> Result<(), Fault> {
	let http_scheme = base_url
		.split_once("://")
		.is_some_and(|(scheme, _)| {
			scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
		});

	let valid = http_scheme
		&& Url::parse(base_url)
			.is_ok_and(|url| url.has_host() && url.query().is_none() && url.fragment().is_none());

	if !valid {
		return Err("base_url requires HTTP or HTTPS, a host and no query or fragment".into());
	}

	Ok(())
}

#[implement(Receiver)]
fn check_credential(&self) -> Result<(), Fault> {
	let inline = self
		.authorization
		.as_deref()
		.is_some_and(|secret| !secret.is_empty());

	match (inline, &self.authorization_file) {
		| (true, None) => Ok(()),
		| (true, Some(_)) =>
			Err("sets its secret both inline and in authorization_file; set one".into()),
		| (false, None) => Err("authorization or authorization_file is required".into()),
		| (false, Some(path)) => check_secret_file(path),
	}
}

fn check_secret_file(path: &Path) -> Result<(), Fault> {
	let shown = path.display();

	match read_to_string(path) {
		| Ok(secret) if !secret.trim().is_empty() => Ok(()),
		| Ok(_) => Err(format!("authorization_file {shown} is empty").into()),
		| Err(error) => Err(format!("authorization_file {shown} is unreadable: {error}").into()),
	}
}

/// The settings that load but do not work as written.
///
/// A listed callback no seat asks has no effect. Draupnir returns a 404 for a
/// callback it does not route; if that callback fails closed, Tuwunel refuses
/// every action that invokes it.
#[implement(Receiver)]
pub fn warnings(&self) -> impl Iterator<Item = Warning> + '_ {
	let draupnir = self.brand == Some(Brand::Draupnir);
	let unasked = self
		.enabled_callbacks
		.iter()
		.flatten()
		.copied()
		.filter(|callback| !callback.asked())
		.map(Warning::Unasked);

	let unrouted = draupnir
		.then_some(self.callbacks())
		.into_iter()
		.flatten()
		.copied()
		.filter(|callback| !DRAUPNIR_ROUTES.contains(callback) && !self.fails_open(*callback))
		.map(Warning::Unrouted);

	unasked.chain(unrouted)
}

/// The callbacks this receiver is asked, as written or its brand's default.
///
/// Every receiver has one or the other: an entry without a brand and without
/// `enabled_callbacks` fails at load.
#[implement(Receiver)]
#[must_use]
pub fn callbacks(&self) -> &[Callback] {
	self.enabled_callbacks
		.as_deref()
		.or_else(|| self.brand.map(Brand::callbacks))
		.unwrap_or_default()
}

/// Whether this receiver is asked the callback.
#[implement(Receiver)]
#[must_use]
pub fn enables(&self, callback: Callback) -> bool { self.callbacks().contains(&callback) }

/// Whether a fault of this receiver admits the action the callback asks about.
///
/// The `fail_open` entry decides when present, else the callback's default.
#[implement(Receiver)]
#[must_use]
pub fn fails_open(&self, callback: Callback) -> bool {
	self.fail_open
		.get(&callback)
		.copied()
		.unwrap_or_else(|| callback.fails_open_by_default())
}

/// The URL a callback is posted to: the prefix, a `/` and the callback's
/// name.
#[implement(Receiver)]
#[must_use]
pub fn url(&self, callback: Callback) -> CallbackUrl {
	[self.prefix(), "/", callback.as_str()]
		.into_iter()
		.collect()
}

/// The prefix callbacks are appended to, without a trailing `/`.
#[implement(Receiver)]
#[must_use]
pub fn prefix(&self) -> &str {
	self.prefix
		.as_deref()
		.unwrap_or_else(|| trimmed(&self.base_url))
}

/// The brand's name, as its table is written.
#[implement(Brand)]
#[must_use]
pub fn as_str(self) -> &'static str {
	match self {
		| Self::Meowlnir => "meowlnir",
		| Self::Draupnir => "draupnir",
	}
}

/// The callbacks a receiver of this brand is asked unless it lists its own.
///
/// Meowlnir's default omits `user_may_invite`, which on an inbound invite
/// repeats the federated check; Draupnir routes no federated callback.
#[implement(Brand)]
#[must_use]
pub fn callbacks(self) -> &'static [Callback] {
	match self {
		| Self::Meowlnir => MEOWLNIR_CALLBACKS,
		| Self::Draupnir => DRAUPNIR_CALLBACKS,
	}
}

impl Callback {
	/// Every callback the module defines.
	pub const ALL: [Self; 11] = [
		Self::UserMayInvite,
		Self::UserMayJoinRoom,
		Self::FederatedUserMayInvite,
		Self::CheckEventForSpam,
		Self::UserMayCreateRoom,
		Self::UserMayCreateRoomAlias,
		Self::UserMayPublishRoom,
		Self::CheckLoginForSpam,
		Self::UserMaySend3pidInvite,
		Self::CheckUsernameForSpam,
		Self::AcceptMakeJoin,
	];
}

/// The callback's position in [`Callback::ALL`], for tables indexed by
/// callback.
///
/// Each arm must stay equal to its callback's place in the list when a
/// callback is added or the list reordered; a test pins the two together.
impl From<Callback> for usize {
	fn from(callback: Callback) -> Self {
		match callback {
			| Callback::UserMayInvite => 0,
			| Callback::UserMayJoinRoom => 1,
			| Callback::FederatedUserMayInvite => 2,
			| Callback::CheckEventForSpam => 3,
			| Callback::UserMayCreateRoom => 4,
			| Callback::UserMayCreateRoomAlias => 5,
			| Callback::UserMayPublishRoom => 6,
			| Callback::CheckLoginForSpam => 7,
			| Callback::UserMaySend3pidInvite => 8,
			| Callback::CheckUsernameForSpam => 9,
			| Callback::AcceptMakeJoin => 10,
		}
	}
}

/// The callback's name, the last segment of its route.
#[implement(Callback)]
#[must_use]
pub fn as_str(self) -> &'static str {
	match self {
		| Self::UserMayInvite => "user_may_invite",
		| Self::UserMayJoinRoom => "user_may_join_room",
		| Self::FederatedUserMayInvite => "federated_user_may_invite",
		| Self::CheckEventForSpam => "check_event_for_spam",
		| Self::UserMayCreateRoom => "user_may_create_room",
		| Self::UserMayCreateRoomAlias => "user_may_create_room_alias",
		| Self::UserMayPublishRoom => "user_may_publish_room",
		| Self::CheckLoginForSpam => "check_login_for_spam",
		| Self::UserMaySend3pidInvite => "user_may_send_3pid_invite",
		| Self::CheckUsernameForSpam => "check_username_for_spam",
		| Self::AcceptMakeJoin => "accept_make_join",
	}
}

/// Whether a seat asks the callback.
///
/// Every name loads, but one without a seat is never sent.
#[implement(Callback)]
#[must_use]
pub fn asked(self) -> bool {
	matches!(
		self,
		Self::UserMayInvite
			| Self::UserMayJoinRoom
			| Self::FederatedUserMayInvite
			| Self::CheckEventForSpam
			| Self::UserMayCreateRoom
			| Self::UserMayCreateRoomAlias
			| Self::UserMayPublishRoom
			| Self::CheckLoginForSpam
	)
}

/// The text a refusal carries when the receiver gave none.
///
/// Users see it as the reason their action was refused, so it names the
/// action and never the receiver.
#[implement(Callback)]
#[must_use]
pub fn refusal(self) -> &'static str {
	match self {
		| Self::UserMayInvite | Self::FederatedUserMayInvite | Self::UserMaySend3pidInvite =>
			"This invite was refused by the server's antispam service.",
		| Self::UserMayJoinRoom | Self::AcceptMakeJoin =>
			"This join was refused by the server's antispam service.",
		| Self::CheckEventForSpam => "This event was refused by the server's antispam service.",
		| Self::UserMayCreateRoom =>
			"This room creation was refused by the server's antispam service.",
		| Self::UserMayCreateRoomAlias =>
			"This room alias was refused by the server's antispam service.",
		| Self::UserMayPublishRoom =>
			"Publishing this room was refused by the server's antispam service.",
		| Self::CheckLoginForSpam => "This login was refused by the server's antispam service.",
		| Self::CheckUsernameForSpam =>
			"This username was refused by the server's antispam service.",
	}
}

/// Whether a fault admits the action when `fail_open` does not name the
/// callback.
///
/// Invites and the join veto fail closed; everything else fails open.
#[implement(Callback)]
#[must_use]
pub fn fails_open_by_default(self) -> bool {
	!matches!(
		self,
		Self::UserMayInvite
			| Self::FederatedUserMayInvite
			| Self::UserMaySend3pidInvite
			| Self::AcceptMakeJoin
	)
}

impl fmt::Display for Warning {
	fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
		match *self {
			| Self::Unasked(callback) =>
				write!(fmt, "{} is never asked by this server", callback.as_str()),
			| Self::Unrouted(callback) => write!(
				fmt,
				"Draupnir answers {} with a 404; it fails closed, so Tuwunel refuses every \
				 action that invokes it",
				callback.as_str()
			),
		}
	}
}
