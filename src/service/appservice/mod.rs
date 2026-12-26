mod interest;
mod namespace_regex;
mod ping;
pub mod proxy;
mod query;
mod registration_info;
pub(crate) mod request;
#[cfg(test)]
mod tests;
mod thirdparty;

#[cfg(unix)]
use std::sync::Mutex;
use std::{
	collections::{BTreeMap, btree_map::Values},
	ffi::OsStr,
	fs::{metadata, read, read_dir},
	iter::{Filter, once},
	mem::replace,
	path::{Path, PathBuf},
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
};

use async_trait::async_trait;
use futures::{FutureExt, Stream, StreamExt, TryStreamExt};
use reqwest::Client;
use ruma::{RoomAliasId, RoomId, UserId, api::appservice::Registration};
use serde_yaml::{from_slice as from_yaml, to_string as to_yaml};
use tokio::sync::{RwLock, RwLockReadGuard, SetOnce};
#[cfg(unix)]
use tuwunel_core::smallstr::SmallString;
use tuwunel_core::{
	Err, Result,
	config::{AppService, Config},
	defer, err, error, implement,
	itertools::Itertools,
	utils::{
		BoolExt,
		stream::{IterStream, automatic_width},
	},
	warn,
};
use tuwunel_database::Map;

pub use self::{
	interest::Ids,
	namespace_regex::NamespaceRegex,
	registration_info::{IS_JOINED_SCOPE, PROXY_PREFIXES, RegistrationInfo, proxy_claim},
};
#[cfg(unix)]
use crate::client::make_appservice_unix;

#[cfg(unix)]
type SocketPath = SmallString<[u8; 64]>;

/// Tests whether an `appservice_dir` entry is a file to read.
///
/// An error ends the walk of the registrations.
type IsFile = fn(&Path) -> Result<bool>;

pub struct Service {
	registration_info: RwLock<Registrations>,
	/// Live client pools indexed by socket path.
	///
	/// Entries persist for the service lifetime, including after unregistration.
	#[cfg(unix)]
	unix_clients: Mutex<BTreeMap<SocketPath, Client>>,

	/// Set once the boot-time load ends, however it ends.
	loaded: SetOnce<()>,

	/// Set once a load, at startup or by a reload, has taken every registration.
	complete: SetOnce<()>,

	/// Whether the registry holds a registration with a URL, stored under its
	/// write guard.
	receiving: AtomicBool,
	services: Arc<crate::services::OnceServices>,
	db: Data,
}

struct Data {
	id_appserviceregistrations: Arc<Map>,
}

/// The registry: each loaded registration by its id.
///
/// While the boot-time load runs, or after it failed, the registry may hold
/// only some of the registrations; [`Service::ready`] reports whether a load
/// has taken them all.
pub type Registrations = BTreeMap<String, RegistrationInfo>;

const KNOWN_SCOPES: [&str; 1] = [IS_JOINED_SCOPE];

// The proxied paths native LiveKit serves itself, after their version segments.
const NATIVE_LIVEKIT_PATHS: [&str; 2] =
	["rtc/livekit/get_token", "rtc/livekit/delegate_delayed_leave"];

/// The registrations [`receivers`] yields.
///
/// A named type rather than an opaque one, so a caller may shorten its borrow
/// of the registry.
pub type Receivers<'a> =
	Filter<Values<'a, String, RegistrationInfo>, fn(&&RegistrationInfo) -> bool>;

#[async_trait]
impl crate::Service for Service {
	fn build(args: &crate::Args<'_>) -> Result<Arc<Self>> {
		Ok(Arc::new(Self {
			registration_info: RwLock::new(BTreeMap::new()),
			#[cfg(unix)]
			unix_clients: Mutex::default(),
			loaded: SetOnce::new(),
			complete: SetOnce::new(),
			receiving: AtomicBool::new(false),
			services: args.services.clone(),
			db: Data {
				id_appserviceregistrations: args.db["id_appserviceregistrations"].clone(),
			},
		}))
	}

	async fn worker(self: Arc<Self>) -> Result {
		defer! {{
			self.loaded.set(()).ok();
		}}

		self.load().await?;
		self.complete.set(()).ok();

		Ok(())
	}

	fn name(&self) -> &str { crate::service::make_name(std::module_path!()) }
}

impl Service {
	/// Registers an appservice and persists it for later startups.
	///
	/// An id this method registered before is replaced, and its cached room
	/// participation is dropped. An id loaded from the configuration or
	/// `appservice_dir` is refused, since both would load at the next startup
	/// and collide. A scope this server does not know is refused too, as is an
	/// invalid proxy claim or one another appservice holds.
	pub async fn register_appservice(&self, registration: Registration) -> Result {
		self.loaded().await;

		let id = registration.id.clone();

		let yaml = to_yaml(&registration)?;

		let registration_info =
			RegistrationInfo::new(registration, self.services.globals.server_name())?;

		if let Some(scope) = registration_info.unknown_scope() {
			return Err!("Unknown scope {scope:?} in appservice {id}");
		}

		if let Err(error) = proxy_claim(&registration_info.registration) {
			return Err!("Invalid proxy claim in appservice {id}: {error}");
		}

		let mut registrations = self.registration_info.write().await;

		if registrations.contains_key(&id) && self.is_persisted(&id).await.is_false() {
			return Err!("Cannot replace config appservice {id}");
		}

		if let Some(holder) = claim_holder(&registrations, &registration_info) {
			return Err!("Appservice {holder} already claims the proxy prefix of {id}");
		}

		self.admit_registration(&registrations, &registration_info)
			.await?;

		self.warn_native_livekit(&registration_info);
		self.db
			.id_appserviceregistrations
			.insert(&id, yaml);

		// Room participation lookups run under a registry read guard, so none
		// built on the replaced registration outlives this write guard.
		self.services
			.state_cache
			.clear_appservice_in_room_cache_for(&id);

		registrations.insert(id, registration_info);
		self.note_receivers(&registrations);

		Ok(())
	}

	pub async fn unregister_appservice(&self, appservice_id: &str) -> Result {
		self.loaded().await;

		let mut registrations = self.registration_info.write().await;

		if !registrations.contains_key(appservice_id) {
			return Err!("Appservice not found");
		}

		if self.is_persisted(appservice_id).await.is_false() {
			return Err!("Cannot unregister config appservice");
		}

		// removes the appservice registration info
		registrations
			.remove(appservice_id)
			.ok_or_else(|| err!("Appservice not found"))?;

		self.note_receivers(&registrations);

		// remove the appservice from the database
		self.db
			.id_appserviceregistrations
			.remove(appservice_id);

		// deletes all active requests for the appservice if there are any so we stop
		// sending to the URL
		self.services
			.sending
			.cleanup_events(Some(appservice_id), None, None)
			.await
	}

	pub async fn get_registration(&self, id: &str) -> Option<Registration> {
		self.registration_info
			.read()
			.await
			.get(id)
			.cloned()
			.map(|info| info.registration)
	}

	/// Retrieve a registration with its compiled namespaces (`sender`,
	/// `is_user_match`), which a bare `Registration` lacks.
	pub async fn get_registration_info(&self, id: &str) -> Option<RegistrationInfo> {
		self.registration_info
			.read()
			.await
			.get(id)
			.cloned()
	}

	pub async fn find_from_access_token(&self, token: &str) -> Result<RegistrationInfo> {
		self.read()
			.await
			.values()
			.find(|info| info.registration.as_token == token)
			.cloned()
			.ok_or_else(|| err!(Request(NotFound("Missing or invalid appservice token"))))
	}

	/// MSC4512: the registration whose proxy claim covers a proxied path.
	///
	/// `remainder` is the path after its version segments, as
	/// [`proxy::split_path`] returns it. At most one registration holds a
	/// prefix, so at most one matches.
	pub async fn find_proxy_claim(&self, remainder: &str) -> Option<RegistrationInfo> {
		self.read()
			.await
			.values()
			.find(|info| info.proxy_covers(remainder))
			.cloned()
	}

	/// Checks if a given user id matches any exclusive appservice regex
	pub async fn is_exclusive_user_id(&self, user_id: &UserId) -> bool {
		self.read()
			.await
			.values()
			.any(|info| info.is_exclusive_user_match(user_id))
	}

	/// Checks if a given user id matches any appservice's user namespace.
	pub async fn is_interested_in_user(&self, user_id: &UserId) -> bool {
		self.read()
			.await
			.values()
			.any(|info| info.is_user_match(user_id))
	}

	/// Checks if a given room alias matches any exclusive appservice regex
	pub async fn is_exclusive_alias(&self, alias: &RoomAliasId) -> bool {
		self.read()
			.await
			.values()
			.any(|info| info.aliases.is_exclusive_match(alias.as_str()))
	}

	/// Checks if a given room id matches any exclusive appservice regex
	///
	/// TODO: use this?
	pub async fn is_exclusive_room_id(&self, room_id: &RoomId) -> bool {
		self.read()
			.await
			.values()
			.any(|info| info.rooms.is_exclusive_match(room_id.as_str()))
	}

	pub fn iter_ids(&self) -> impl Stream<Item = String> + Send {
		self.read()
			.map(|info| info.keys().cloned().collect::<Vec<_>>())
			.map(IntoIterator::into_iter)
			.map(IterStream::stream)
			.flatten_stream()
	}

	pub fn iter_db_ids(&self) -> impl Stream<Item = Result<Registration>> + Send {
		self.db
			.id_appserviceregistrations
			.keys()
			.and_then(async move |id: &str| Ok(self.get_db_registration(id).await?))
	}

	pub async fn get_db_registration(&self, id: &str) -> Result<Registration> {
		self.db
			.id_appserviceregistrations
			.get(id)
			.await
			.and_then(|ref bytes| from_yaml(bytes).map_err(Into::into))
			.map_err(|e| err!(Database("Invalid appservice {id:?} registration: {e:?}")))
	}

	pub fn read(&self) -> impl Future<Output = RwLockReadGuard<'_, Registrations>> + Send {
		self.registration_info.read()
	}

	/// Waits for the boot-time registration load to finish.
	///
	/// The latch is released on every exit from the worker, a failed or
	/// panicking load included, so a waiter is never stranded on a load that
	/// will not complete.
	#[inline]
	pub async fn loaded(&self) { self.loaded.wait().await; }
}

/// Waits until every registration has been loaded.
///
/// The boot-time load ends the wait when it succeeds. After it failed, the
/// wait goes on until a reload succeeds.
#[implement(Service)]
#[inline]
pub async fn completed(&self) { self.complete.wait().await; }

/// Tests whether every registration has been loaded, by the boot-time load
/// or by a later reload.
///
/// Until then the registry may lack registrations the configuration names.
/// Once true, it stays true.
#[implement(Service)]
#[inline]
#[must_use]
pub fn ready(&self) -> bool { self.complete.initialized() }

/// Snapshots the registrations `matches` selects, in the registry's order.
///
/// The read guard is released before this returns, so a caller may await a
/// request to each appservice. A guard held across such a request would keep a
/// reload waiting, and a waiting reload blocks the lookups that authenticate
/// the appservice's own calls.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
pub async fn registrations_matching<F>(
	&self,
	matches: F,
) -> impl Iterator<Item = Registration> + Send
where
	F: Fn(&RegistrationInfo) -> bool + Send,
{
	self.read()
		.map(move |registrations| {
			registrations
				.values()
				.filter(|info| matches(info))
				.map(|info| info.registration.clone())
				.collect::<Vec<_>>()
				.into_iter()
		})
		.await
}

/// Loads every registration source into the runtime registry.
///
/// Registrations load in the order `registrations` yields them; the first
/// refusal ends the load, and those before it stay loaded. A directory entry
/// that cannot be inspected is passed over, as startup drops no queue for a
/// registration it lacks.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
async fn load(&self) -> Result {
	let config = self.services.server.config.clone();

	self.registrations(&config, |path| Ok(path.is_file()))
		.try_for_each(|registration| self.load_appservice(registration))
		.await
}

/// Loads one registration into the runtime registry at startup.
///
/// An id already loaded is refused, as is an `as_token` another id holds,
/// and a missing sender user is created. An unknown scope is logged and
/// ignored, so a registration written for a later release still loads.
/// An invalid proxy claim, or one an earlier registration holds, is logged
/// and dropped, and the registration loads without it.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub async fn load_appservice(&self, registration: Registration) -> Result {
	let mut registrations = self.registration_info.write().await;
	let info = self
		.prepare_registration(&registrations, registration)
		.await?;

	registrations.insert(info.registration.id.clone(), info);
	self.note_receivers(&registrations);

	Ok(())
}

/// Rebuilds the registry from the configuration and the database.
///
/// The new set is built in full before it replaces the live one, so a
/// refusal returns its error and leaves the previous registrations in
/// service. A swap drops every memoized room participation, and the queued
/// traffic of each registration that left the registry. After a failed
/// boot-time load, the first swap also releases the events held until then.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub async fn reload(&self) -> Result {
	self.loaded().await;

	let mut registrations = self.registration_info.write().await;
	let next = self.collect().await?;
	let previous = replace(&mut *registrations, next);

	self.note_receivers(&registrations);
	self.complete.set(()).ok();

	// Room participation lookups run under a registry read guard, so none
	// built on a replaced registration outlives this write guard.
	self.services
		.state_cache
		.clear_appservice_in_room_cache();

	previous
		.keys()
		.filter(|id| !registrations.contains_key(*id))
		.map(String::as_str)
		.stream()
		.for_each_concurrent(automatic_width(), async |id| {
			self.services
				.sending
				.cleanup_events(Some(id), None, None)
				.await
				.inspect_err(|e| error!(%id, %e, "Failed to drop a removed appservice's queue"))
				.ok();
		})
		.await;

	Ok(())
}

/// Builds the registration set the configuration and database name, apart
/// from the live registry.
///
/// The first registration refused ends the walk with its error, so the set is
/// returned only when every registration was admitted. A directory entry that
/// cannot be inspected is refused too, so a reload never takes an unreadable
/// registration for a removed one.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
async fn collect(&self) -> Result<Registrations> {
	let config = self.services.server.config.clone();

	self.registrations(&config, |path| Ok(metadata(path)?.is_file()))
		.try_fold(Registrations::new(), async |mut next, registration| {
			let info = self
				.prepare_registration(&next, registration)
				.await?;

			next.insert(info.registration.id.clone(), info);

			Ok(next)
		})
		.await
}

/// Yields every registration `config` and the database name, in startup order.
///
/// The configured `appservice` table comes first, then any YAML under
/// `appservice_dir`, then the registrations persisted by the admin command. A
/// source that cannot be read yields its error in place, and `is_file` rules
/// on each directory entry.
#[implement(Service)]
fn registrations<'a>(
	&'a self,
	config: &'a Config,
	is_file: IsFile,
) -> impl Stream<Item = Result<Registration>> + Send + 'a {
	let inline = config.appservice.iter().map(inline_registration);

	let listed = config
		.appservice_dir
		.as_deref()
		.into_iter()
		.flat_map(move |dir| dir_registrations(dir, is_file));

	inline
		.chain(listed)
		.stream()
		.chain(self.iter_db_ids())
}

/// Builds the registration configured inline under `id`.
///
/// An empty `id` key takes the table's name; any other must match it.
fn inline_registration((id, appservice): (&String, &AppService)) -> Result<Registration> {
	if !appservice.id.is_empty() && appservice.id != *id {
		return Err!(Config(
			"id",
			"Registration ID {:?} does not match the configured {id:?}",
			appservice.id
		));
	}

	Ok(AppService { id: id.clone(), ..appservice.clone() }.into())
}

/// Reads the registrations in each `.yaml` or `.yml` file directly under `dir`.
///
/// Subdirectories and other files are passed over. A directory that cannot be
/// read yields one error, and an entry or file that cannot be read or parsed
/// yields its own.
fn dir_registrations(
	dir: &Path,
	is_file: IsFile,
) -> impl Iterator<Item = Result<Registration>> + Send + use<> {
	let entries =
		read_dir(dir).map_err(|e| err!(Config("appservice_dir", "Failed to read {dir:?}: {e}")));

	once(entries)
		.flatten_ok()
		.map(|entry| -> Result<_> { Ok(entry??.path()) })
		.map(move |path| path.and_then(|path| read_registration(path, is_file)))
		.flatten_ok()
}

/// Reads the registration in a `.yaml` or `.yml` file, `None` for any other
/// entry.
///
/// An entry so named is passed over when `is_file` finds it is no file, while
/// an error from that test is returned.
fn read_registration(path: PathBuf, is_file: IsFile) -> Result<Option<Registration>> {
	let named = path
		.extension()
		.and_then(OsStr::to_str)
		.is_some_and(|ext| matches!(ext, "yaml" | "yml"));

	if !named || !is_file(&path)? {
		return Ok(None);
	}

	let bytes = read(path)?;

	Ok(Some(from_yaml(&bytes)?))
}

/// Admits one registration against `registrations` and returns it for the
/// caller to insert, under the rules `load_appservice` states.
///
/// Admission may create the registration's sender user; `registrations` itself
/// is left to the caller to change.
#[implement(Service)]
async fn prepare_registration(
	&self,
	registrations: &Registrations,
	registration: Registration,
) -> Result<RegistrationInfo> {
	let registration_info =
		RegistrationInfo::new(registration, self.services.globals.server_name())?;

	let id = &registration_info.registration.id;

	if let Some(scope) = registration_info.unknown_scope() {
		warn!(%id, %scope, "Ignoring an unknown scope in the appservice registration");
	}

	if let Err(error) = proxy_claim(&registration_info.registration) {
		warn!(%id, %error, "Ignoring the invalid proxy claim in the appservice registration");
	}

	if registrations.contains_key(id) {
		return Err!("Duplicate id: {id}");
	}

	let registration_info = match claim_holder(registrations, &registration_info) {
		| None => registration_info,
		| Some(holder) => {
			warn!(%id, %holder, "Ignoring a proxy claim another appservice holds");
			registration_info.without_proxy_claim()
		},
	};

	self.admit_registration(registrations, &registration_info)
		.await?;

	self.warn_native_livekit(&registration_info);

	Ok(registration_info)
}

/// Tests whether an event appended now may concern a registration.
///
/// Until every registration has been loaded the registry may lack one, so it may;
/// after that, only while some registration has a URL. An event appended while
/// this is false stages no handoff, so no later registration receives it; a
/// staged handoff reaches whichever registrations match when the runner reads
/// it.
#[implement(Service)]
#[inline]
#[must_use]
pub fn may_receive(&self) -> bool { !self.ready() || self.receiving.load(Ordering::Acquire) }

/// Records whether `registrations` holds a registration with a URL.
///
/// The caller holds the registry's write guard, so the last write's answer is
/// the one that stands.
#[implement(Service)]
fn note_receivers(&self, registrations: &Registrations) {
	let receiving = receivers(registrations).next().is_some();

	self.receiving.store(receiving, Ordering::Release);
}

/// The registrations a sender may queue traffic for.
///
/// A registration without a URL asked for no traffic, so it is left out.
pub fn receivers(registrations: &Registrations) -> Receivers<'_> {
	let has_destination: fn(&&RegistrationInfo) -> bool = |info| info.has_destination();

	registrations.values().filter(has_destination)
}

/// MSC4502: the first requested scope this server does not know.
///
/// Such a scope grants nothing, since `has_scope` is only asked about known
/// ones; it is most likely a typo the operator should hear about.
#[implement(RegistrationInfo)]
#[must_use]
pub fn unknown_scope(&self) -> Option<&str> {
	self.registration
		.scopes
		.iter()
		.map(String::as_str)
		.find(|scope| !KNOWN_SCOPES.contains(scope))
}

/// MSC4512: the id of another registration holding the same proxy prefix.
///
/// The registration's own id is passed over, so re-registering it works.
fn claim_holder<'a>(
	registrations: &'a Registrations,
	registration_info: &RegistrationInfo,
) -> Option<&'a str> {
	let prefix = registration_info.proxy_prefix?;
	let id = &registration_info.registration.id;

	registrations
		.values()
		.find(|loaded| loaded.registration.id != *id && loaded.proxy_prefix == Some(prefix))
		.map(|holder| holder.registration.id.as_str())
}

/// Refuses an `as_token` another id holds, and creates a missing sender user.
///
/// The caller inserts the registration under the same write guard.
#[implement(Service)]
async fn admit_registration(
	&self,
	registrations: &Registrations,
	registration_info: &RegistrationInfo,
) -> Result {
	//TODO: Check for collisions between exclusive appservice namespaces

	let id = &registration_info.registration.id;
	let token_holder = registrations
		.values()
		.map(|loaded| &loaded.registration)
		.find(|loaded| {
			loaded.id != *id && loaded.as_token == registration_info.registration.as_token
		})
		.map(|holder| &holder.id);

	if let Some(holder) = token_holder {
		return Err!("Duplicate as_token: {holder} {id}");
	}

	self.services
		.users
		.create_if_absent(&registration_info.sender, None, None)
		.await
}

/// Warns that native LiveKit answers requests the proxy claim covers.
///
/// A native route owns its exact path and is matched before the proxy, so with
/// `[global.livekit]` set the claim keeps only the LiveKit paths native LiveKit
/// does not serve. It is a warning rather than a refusal, so the registration
/// still loads with everything else it grants.
#[implement(Service)]
fn warn_native_livekit(&self, registration_info: &RegistrationInfo) {
	let shadowed = self.services.config.livekit.is_enabled()
		&& NATIVE_LIVEKIT_PATHS
			.iter()
			.any(|path| registration_info.proxy_covers(path));

	if let Some(claim) = registration_info
		.proxy_prefix
		.filter(|_| shadowed)
	{
		let id = &registration_info.registration.id;

		warn!(
			%id,
			%claim,
			"Native LiveKit answers the get_token and delegate_delayed_leave requests this \
			 appservice's proxy claim covers"
		);
	}
}

/// Whether `register_appservice` persisted this id, which an id loaded from
/// the configuration or `appservice_dir` never is.
#[implement(Service)]
async fn is_persisted(&self, id: &str) -> bool {
	self.db
		.id_appserviceregistrations
		.exists(id)
		.await
		.is_ok()
}

#[implement(Service)]
fn transport<'a>(&self, url: &'a str) -> Result<(&'a str, Client)> {
	match socket_path(url)? {
		| None => Ok((url, self.services.client.appservice.clone())),
		#[cfg(not(unix))]
		| Some(_) => Err!("Unix sockets are not supported on this platform"),
		#[cfg(unix)]
		| Some(path) => Ok(("http://localhost", self.unix_client(path)?)),
	}
}

#[cfg(unix)]
#[implement(Service)]
fn unix_client(&self, path: &str) -> Result<Client> {
	let mut clients = self.unix_clients.lock().expect("locked");

	match clients.get(path) {
		| Some(client) => Ok(client.clone()),
		| None => {
			let client = make_appservice_unix(&self.services, path)?;

			clients.insert(path.into(), client.clone());
			Ok(client)
		},
	}
}

/// The registration's URL, absent when it asks for no traffic.
///
/// A `null` or empty URL is taken as absent too.
fn destination(registration: &Registration) -> Option<&str> {
	registration
		.url
		.as_deref()
		.filter(|url| !url.is_empty() && *url != "null")
}

fn socket_path(url: &str) -> Result<Option<&str>> {
	url.split_once(':')
		.filter(|(scheme, _)| scheme.eq_ignore_ascii_case("unix"))
		.map(|(_, path)| path.strip_prefix("//").unwrap_or(path))
		.map(|path| {
			path.starts_with('/')
				.then_some(path)
				.ok_or_else(|| err!("Appservice Unix socket URL must name an absolute path"))
		})
		.transpose()
}
