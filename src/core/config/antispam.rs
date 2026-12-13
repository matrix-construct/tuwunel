//! Configures the HTTP antispam receivers asked before invites and joins.
//!
//! A receiver is any program answering the `synapse-http-antispam` contract.
//! Its keys sit directly under its entry or inside one brand table, and every
//! entry resolves at load into a [`Receiver`] that carries its callback prefix,
//! callbacks and credential, so nothing past this module knows about brands.

use std::{borrow::Cow, collections::BTreeMap, fmt, iter::from_fn, path::PathBuf};

use derive_more::Debug;
use ruma::{OwnedRoomId, RoomId};
use serde::{
	Deserialize, Deserializer,
	de::{self, MapAccess},
};
use serde_json::Value as JsonValue;
use smallstr::SmallString;
use smallvec::SmallVec;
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

/// Lists the antispam receivers asked before invites and joins.
///
/// Before an invite or a join, Tuwunel asks each configured receiver over
/// HTTP, as the `synapse-http-antispam` module does for Synapse, and refuses
/// the action when one refuses it. Receivers are asked in the order of their
/// IDs, and the first refusal ends the walk. Meowlnir and Draupnir take a
/// brand table, which supplies the callback path and the callbacks; any other
/// receiver takes its keys directly under its ID.
///
/// ```toml
/// [global.antispam.community.meowlnir]
/// base_url = "http://127.0.0.1:29339"
/// management_room = "!managementroom:example.com"
/// authorization_file = "/run/secrets/meowlnir_antispam"
///
/// [global.antispam.server.draupnir]
/// base_url = "http://localhost:8080"
/// authorization = "secret"
/// ```
///
/// `check_username_for_spam` is never sent.
#[derive(Deserialize)]
struct Settings {
	/// The receiver's callback prefix; each callback's name is appended to it.
	///
	/// In a brand table, a `base_url` without a path is the bot's address and
	/// the brand's path is appended; one with a path is used as written. A
	/// Meowlnir `management_room` always makes it the bot's address.
	///
	/// reloadable: yes
	/// config-example: "https://antispam.example.com/callbacks"
	base_url: Option<String>,

	/// The secret sent as a bearer token with every request.
	///
	/// Set this or `authorization_file`, not both.
	///
	/// display: sensitive
	/// reloadable: yes
	authorization: Option<String>,

	/// A file holding the secret, read for every request.
	///
	/// reloadable: yes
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
	enabled_callbacks: Option<Callbacks>,

	/// Whether a callback whose receiver cannot answer admits the action.
	///
	/// Joins, events, room creation, aliases, publication and logins fail
	/// open by default; invites and `accept_make_join` fail closed.
	///
	/// reloadable: yes
	/// default: {}
	fail_open: Option<BTreeMap<Callback, bool>>,

	/// Seconds to wait for each answer.
	///
	/// reloadable: yes
	/// default: 10
	timeout: Option<u64>,

	/// Meowlnir's management room, whose callback path Tuwunel builds.
	management_room: Option<OwnedRoomId>,

	/// Whether every join is offered to Meowlnir's `accept_make_join`.
	check_all_joins: Option<bool>,

	/// A brand table's name for `authorization`.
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

const MEOWLNIR_CALLBACKS: &[Callback] =
	&[Callback::FederatedUserMayInvite, Callback::UserMayJoinRoom];

const DRAUPNIR_CALLBACKS: &[Callback] = &[Callback::UserMayInvite, Callback::UserMayJoinRoom];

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

	fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
		entries(map).map(receiver).collect()
	}
}

fn entries<'de, A>(mut map: A) -> impl Iterator<Item = Result<(Id, Entry), A::Error>>
where
	A: MapAccess<'de>,
{
	from_fn(move || map.next_entry().transpose())
}

fn receiver<E>(entry: Result<(Id, Entry), E>) -> Result<(Id, Receiver), E>
where
	E: de::Error,
{
	let (id, entry) = entry?;
	let receiver = Receiver::resolve(&id, entry)
		.map_err(|error| E::custom(format_args!("antispam receiver {id:?}: {error}")))?;

	Ok((id, receiver))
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
	matches!(self, Self::UserMayInvite | Self::UserMayJoinRoom | Self::FederatedUserMayInvite)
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
