#[cfg(test)]
mod tests;

use std::{iter::once, sync::Arc, time::Duration};

use futures::{Stream, StreamExt, TryStreamExt};
use http::StatusCode;
use ruma::{
	OwnedRoomAliasId, OwnedRoomId, OwnedServerName, OwnedUserId, RoomAliasId, RoomId,
	RoomOrAliasId, ServerName, UserId,
	api::{
		error::{ErrorBody, ErrorKind},
		federation::query::get_room_information::v1::Request,
	},
	events::StateEventType,
};
use tokio::time::timeout;
use tuwunel_core::{
	Err, Error, Result, boxed, debug, debug_warn, err, implement,
	itertools::Itertools,
	result::NotFound,
	utils::{IterStream, MutexMap, MutexMapGuard, TryReadyExt, shuffle, stream::TryIgnore},
	warn,
};
use tuwunel_database::{Deserialized, Handle, Ignore, Interfix, Map, Txn, serialize_key};
use tuwunel_matrix::Event;

use crate::appservice::RegistrationInfo;

/// How long a remote alias's server has to be found and to answer.
const QUERY_LIMIT: Duration = Duration::from_secs(15);

/// How long an appservice has to make a room for another server's lookup.
///
/// Some servers give up on their lookup after ten seconds, and a late answer
/// counts to them as a failure of this server.
const SERVER_LIMIT: Duration = Duration::from_secs(8);

/// An alias held free for one creation until the guard drops.
///
/// Dropping it ends the reservation and writes nothing; its holder writes the
/// alias with `set_alias_by` first.
pub type Reservation = MutexMapGuard<OwnedRoomAliasId, ()>;

pub struct Service {
	db: Data,

	/// Serializes the creations of each alias from the re-read that finds it
	/// free to the write that maps it.
	///
	/// An entry exists only while a caller holds or awaits it. createRoom takes
	/// it first, before the count permit and the room's state lock, and the
	/// directory route takes it alone; nothing awaits it under a room mutex or
	/// a count permit. It is not re-entrant, so a holder writes with
	/// `set_alias_by`. `set_alias` (the admin command, admin room creation) and
	/// room upgrade's `move_local_aliases` write without it and replace what
	/// they find.
	reservations: MutexMap<OwnedRoomAliasId, ()>,

	services: Arc<crate::services::OnceServices>,
}

struct Data {
	alias_userid: Arc<Map>,
	alias_roomid: Arc<Map>,
	aliasid_alias: Arc<Map>,
}

impl crate::Service for Service {
	fn build(args: &crate::Args<'_>) -> Result<Arc<Self>> {
		Ok(Arc::new(Self {
			db: Data {
				alias_userid: args.db["alias_userid"].clone(),
				alias_roomid: args.db["alias_roomid"].clone(),
				aliasid_alias: args.db["aliasid_alias"].clone(),
			},
			reservations: MutexMap::new(),
			services: args.services.clone(),
		}))
	}

	fn name(&self) -> &str { crate::service::make_name(std::module_path!()) }
}

/// Refuses a user's alias creation when `allow_room_alias_creation` is off.
///
/// Appservices and server admins are exempt. Callers run it before creating
/// anything, so a refusal leaves no room or alias behind.
#[implement(Service)]
#[tracing::instrument(skip(self, appservice_info), level = "trace")]
pub async fn creation_check(
	&self,
	user_id: &UserId,
	appservice_info: Option<&RegistrationInfo>,
) -> Result {
	if self.services.config.rooms.allow_alias_creation
		|| appservice_info.is_some()
		|| self.services.admin.user_is_admin(user_id).await
	{
		return Ok(());
	}

	Err!(Request(Forbidden("Room alias creation has been disabled.")))
}

/// Refuses a user's alias for a room they are not joined to.
///
/// Appservices and server admins are exempt, so a bridge or an admin can name
/// a room it is not in. A room that does not exist has no members, so it is
/// refused the same way.
#[implement(Service)]
#[tracing::instrument(skip(self, appservice_info), level = "trace")]
pub async fn membership_check(
	&self,
	user_id: &UserId,
	room_id: &RoomId,
	appservice_info: Option<&RegistrationInfo>,
) -> Result {
	if appservice_info.is_some()
		|| self.services.admin.user_is_admin(user_id).await
		|| self
			.services
			.state_cache
			.try_is_joined(user_id, room_id)
			.await?
	{
		return Ok(());
	}

	Err!(Request(Forbidden("You must be joined to the room to create an alias for it.")))
}

/// Maps a free local alias to a room on a user's behalf, or returns false and
/// writes nothing when the alias already maps a room.
///
/// Creations of one alias are serialized, so none replaces another; each
/// endpoint answers a taken alias in its own terms.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub async fn create_alias_by(
	&self,
	alias: &RoomAliasId,
	room_id: &RoomId,
	user_id: &UserId,
) -> Result<bool> {
	let Some(_reservation) = self.reserve_alias(alias).await? else {
		return Ok(false);
	};

	self.set_alias_by(alias, room_id, user_id).await?;

	Ok(true)
}

/// Reserves a free local alias until the returned guard drops, or returns
/// `None` when the alias already maps a room.
///
/// A creation writes the alias with `set_alias_by` before dropping its
/// reservation, so no other creation reads the alias free in between, and one
/// that fails first leaves it free. A failed read is the error, never a free
/// alias.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub async fn reserve_alias(&self, alias: &RoomAliasId) -> Result<Option<Reservation>> {
	let reservation = self.reservations.lock(alias).await;
	let mapped = self.resolve_local_alias(alias).await.present()?;
	let reservation = mapped.is_none().then_some(reservation);

	Ok(reservation)
}

impl Service {
	/// Maps a local alias to a room as the server user.
	///
	/// See [`Service::set_alias_by`] for what it replaces.
	pub async fn set_alias(&self, alias: &RoomAliasId, room_id: &RoomId) -> Result {
		self.check_alias_local(alias)?;

		self.set_alias_by(alias, room_id, &self.services.globals.server_user)
			.await
	}

	/// Maps a local alias to a room, moving it from any room it maps already.
	///
	/// One write maps the alias and removes it from the listing of the room it
	/// leaves. It also removes the alias from the listing of the room it joins,
	/// where an older version may have left it, so it is listed there once. A
	/// mapping that cannot be decoded is replaced; one that cannot be read
	/// refuses.
	#[tracing::instrument(skip(self))]
	pub async fn set_alias_by(
		&self,
		alias: &RoomAliasId,
		room_id: &RoomId,
		user_id: &UserId,
	) -> Result {
		self.map_alias(alias, room_id, user_id, Some(user_id))
			.await
	}

	/// Removes a local alias on a user's behalf and returns its room.
	///
	/// The user must be the alias creator, a server admin, or a joined member
	/// permitted to change the room's canonical alias.
	pub async fn remove_alias_by(
		&self,
		alias: &RoomAliasId,
		user_id: &UserId,
	) -> Result<OwnedRoomId> {
		if !self.user_can_remove_alias(alias, user_id).await? {
			return Err!(Request(Forbidden("User is not permitted to remove this alias.")));
		}

		self.remove_alias(alias).await
	}

	/// Removes a local alias from the directory and returns its room.
	///
	/// The returned id names the room the removed mapping pointed at, which a
	/// caller cannot recover afterwards because the alias no longer resolves.
	/// It comes back whether or not the alias was that room's canonical one. One
	/// write removes the mapping, its creator and its listing.
	#[tracing::instrument(skip(self))]
	pub async fn remove_alias(&self, alias: &RoomAliasId) -> Result<OwnedRoomId> {
		let localpart = alias.alias();
		let Ok(room_id): Result<OwnedRoomId> = self
			.db
			.alias_roomid
			.get(&localpart)
			.await
			.deserialized()
		else {
			return Err!(Request(NotFound("Alias does not exist or is invalid.")));
		};

		let txn = self
			.unlist(self.services.db.txn(), alias, &room_id)
			.await?;

		[&self.db.alias_roomid, &self.db.alias_userid]
			.into_iter()
			.fold(txn, |mut txn, map| {
				txn.del_raw(map, localpart);
				txn
			})
			.execute();

		Ok(room_id)
	}

	#[inline]
	pub async fn maybe_resolve(&self, room: &RoomOrAliasId) -> Result<OwnedRoomId> {
		match <&RoomId>::try_from(room) {
			| Ok(room_id) => Ok(room_id.to_owned()),
			| Err(alias) => Ok(self.resolve_alias(alias).await?.0),
		}
	}

	/// Resolves a room ID or alias to a room ID and the servers to ask about it.
	///
	/// An alias answers with the servers of its lookup, followed by the ones the
	/// caller names, each once. A room ID has the caller's servers alone.
	///
	/// # Errors
	///
	/// Returns an error if the alias cannot be resolved.
	pub async fn maybe_resolve_with_servers(
		&self,
		room: &RoomOrAliasId,
		servers: Option<&[OwnedServerName]>,
	) -> Result<(OwnedRoomId, Vec<OwnedServerName>)> {
		match <&RoomId>::try_from(room) {
			| Ok(room_id) => Ok((room_id.to_owned(), Vec::from(servers.unwrap_or_default()))),
			| Err(alias) => {
				let (room_id, found) = self.resolve_alias(alias).await?;
				let servers = with_named(found, servers).collect();

				Ok((room_id, servers))
			},
		}
	}

	/// Resolves a room alias to its room ID and the servers to join it through.
	///
	/// For a local alias the alias table is checked first. When that lookup fails,
	/// each appservice whose namespace claims the alias is queried in turn, each for
	/// up to `appservice_client.timeout`. A local result carries no servers.
	///
	/// A remote alias is queried from its server over federation, within
	/// `QUERY_LIMIT`.
	// cross-crate codegen firewall
	#[boxed]
	#[tracing::instrument(skip(self), name = "resolve")]
	pub async fn resolve_alias<'a>(
		&'a self,
		room_alias: &'a RoomAliasId,
	) -> Result<(OwnedRoomId, Vec<OwnedServerName>)> {
		if self.services.globals.alias_is_local(room_alias) {
			if let Ok(room_id) = self.resolve_local_alias(room_alias).await {
				return Ok((room_id, Vec::new()));
			}

			let room_id = self.resolve_appservice_alias(room_alias).await?;

			return Ok((room_id, Vec::new()));
		}

		return self.remote_resolve(room_alias).await;
	}

	async fn remote_resolve(
		&self,
		room_alias: &RoomAliasId,
	) -> Result<(OwnedRoomId, Vec<OwnedServerName>)> {
		let server = room_alias.server_name();

		let request = Request { room_alias: room_alias.to_owned() };

		let response = self
			.services
			.federation
			.execute_lookup(server, request, Some(QUERY_LIMIT))
			.await
			.map_err(|error| gateway_error(server, error))?;

		Ok((response.room_id, response.servers))
	}

	#[tracing::instrument(skip(self), level = "trace")]
	pub async fn resolve_local_alias(&self, alias: &RoomAliasId) -> Result<OwnedRoomId> {
		self.check_alias_local(alias)?;
		self.db
			.alias_roomid
			.get(alias.alias())
			.await
			.deserialized()
	}

	#[tracing::instrument(skip(self), level = "debug")]
	pub fn local_aliases_for_room<'a>(
		&'a self,
		room_id: &'a RoomId,
	) -> impl Stream<Item = &RoomAliasId> + Send + 'a {
		self.try_local_aliases_for_room(room_id)
			.ignore_err()
	}

	#[tracing::instrument(skip(self), level = "debug")]
	pub fn all_local_aliases(&self) -> impl Stream<Item = (&RoomId, &str)> + Send + '_ {
		self.db
			.alias_roomid
			.stream()
			.ignore_err()
			.map(|(alias_localpart, room_id): (&str, &RoomId)| (room_id, alias_localpart))
	}

	async fn user_can_remove_alias(&self, alias: &RoomAliasId, user_id: &UserId) -> Result<bool> {
		self.check_alias_local(alias)?;

		let room_id = self
			.resolve_local_alias(alias)
			.await
			.map_err(|_| err!(Request(NotFound("Alias not found."))))?;

		// The creator of an alias can remove it
		if self
            .who_created_alias(alias).await
            .is_ok_and(|user| user == user_id)
            // Server admins can remove any local alias
            || self.services.admin.user_is_admin(user_id).await
		{
			return Ok(true);
		}

		if !self
			.services
			.state_cache
			.try_is_joined(user_id, &room_id)
			.await?
		{
			return Ok(false);
		}

		// Checking whether the user is able to change canonical aliases of the room
		if let Ok(power_levels) = self
			.services
			.state_accessor
			.get_power_levels(&room_id)
			.await
		{
			return Ok(
				power_levels.user_can_send_state(user_id, StateEventType::RoomCanonicalAlias)
			);
		}

		// If there is no power levels event, only the room creator can change
		// canonical aliases
		if let Ok(event) = self
			.services
			.state_accessor
			.room_state_get(&room_id, &StateEventType::RoomCreate, "")
			.await
		{
			return Ok(event.sender() == user_id);
		}

		Err!(Database("Room has no m.room.create event"))
	}

	async fn who_created_alias(&self, alias: &RoomAliasId) -> Result<OwnedUserId> {
		self.check_alias_local(alias)?;

		self.db
			.alias_userid
			.get(alias.alias())
			.await
			.deserialized()
	}

	/// Resolves a local alias through the appservices whose namespace claims it.
	///
	/// They are asked in turn until the alias maps a room. When none maps it, one
	/// that did not answer makes this a gateway error, since it may have a room
	/// for the alias.
	#[tracing::instrument(skip(self), level = "trace")]
	async fn resolve_appservice_alias(&self, room_alias: &RoomAliasId) -> Result<OwnedRoomId> {
		self.check_alias_local(room_alias)?;

		let claimants = self
			.services
			.appservice
			.registrations_matching(|info| info.aliases.is_match(room_alias.as_str()))
			.await;

		let asked = claimants
			.stream()
			.map(Ok)
			.try_fold(true, async |answered, registration| {
				let answered = self
					.services
					.appservice
					.query_alias(&registration, room_alias)
					.await
					&& answered;

				match self.resolve_local_alias(room_alias).await {
					| Ok(room_id) => Err(room_id),
					| Err(_) => Ok(answered),
				}
			})
			.await;

		match asked {
			| Err(room_id) => Ok(room_id),
			| Ok(true) => Err!(Request(NotFound("Room with alias not found."))),
			| Ok(false) =>
				Err!(Request(ConnectionFailed("The bridge for this alias did not answer."))),
		}
	}

	fn check_alias_local(&self, alias: &RoomAliasId) -> Result {
		if !self.services.globals.alias_is_local(alias) {
			return Err!(Request(InvalidParam("Alias is from another server.")));
		}

		Ok(())
	}

	/// Checks that the caller may use a local alias.
	///
	/// An appservice may name only what its namespace holds, and nothing in
	/// another's exclusive namespace unless its own claim is exclusive too. Anyone
	/// else is kept out of every exclusive namespace.
	#[tracing::instrument(skip(self, appservice_info), level = "trace")]
	pub async fn appservice_checks(
		&self,
		room_alias: &RoomAliasId,
		appservice_info: Option<&RegistrationInfo>,
	) -> Result {
		self.check_alias_local(room_alias)?;

		let namespace = appservice_info.map(|info| &info.aliases);
		let alias = room_alias.as_str();

		if namespace.is_some_and(|namespace| !namespace.is_match(alias)) {
			return Err!(Request(Exclusive("Room alias is not in namespace.")));
		}

		if !namespace.is_some_and(|namespace| namespace.is_exclusive_match(alias))
			&& self
				.services
				.appservice
				.is_exclusive_alias(room_alias)
				.await
		{
			return Err!(Request(Exclusive("Room alias reserved by appservice.")));
		}

		Ok(())
	}
}

fn with_named(
	found: impl IntoIterator<Item = OwnedServerName>,
	named: Option<&[OwnedServerName]>,
) -> impl Iterator<Item = OwnedServerName> {
	let named = named.into_iter().flatten().cloned();

	found.into_iter().chain(named).unique()
}

/// Resolves a local alias for another server that looks it up.
///
/// The appservices that claim the alias have eight seconds in all to make a
/// room for it. A failed lookup is a `404`, since the asking server would count
/// a gateway error against this one. An alias of a third server is a `404` too,
/// without a lookup.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub async fn resolve_for_server(&self, alias: &RoomAliasId) -> Result<OwnedRoomId> {
	self.lookup_for_server(alias)
		.await
		.map_err(|_| err!(Request(NotFound("Room alias not found."))))
}

#[implement(Service)]
async fn lookup_for_server(&self, alias: &RoomAliasId) -> Result<OwnedRoomId> {
	self.check_alias_local(alias)?;

	match timeout(SERVER_LIMIT, self.resolve_alias(alias)).await {
		| Ok(resolved) => resolved.map(|(room_id, _)| room_id),
		// The appservice may have made the room without an answer.
		| Err(_) => self.resolve_local_alias(alias).await,
	}
}

/// Lists the servers a room can be reached through.
///
/// They are the servers of the room's members and those in `found`, which a
/// lookup of the alias named. This server comes first when it is among them, or
/// else the alias's own; the order of the others is random.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip(self, found))]
pub async fn available_servers<Found>(
	&self,
	room_id: &RoomId,
	alias: &RoomAliasId,
	found: Found,
) -> Vec<OwnedServerName>
where
	Found: IntoIterator<Item = OwnedServerName, IntoIter: Send> + Send,
{
	let servers = self
		.services
		.state_cache
		.room_servers(room_id)
		.map(ToOwned::to_owned)
		.chain(found.into_iter().stream())
		.collect()
		.await;

	shuffled_behind(servers, [self.services.globals.server_name(), alias.server_name()])
}

/// Shuffles the distinct servers behind the first of `leaders` among them.
///
/// Without a leader among them, all are shuffled.
fn shuffled_behind(
	mut servers: Vec<OwnedServerName>,
	leaders: [&ServerName; 2],
) -> Vec<OwnedServerName> {
	servers.sort_unstable();
	servers.dedup();
	shuffle(&mut servers);

	let leader = leaders
		.into_iter()
		.find_map(|leader| servers.iter().position(|server| server == leader));

	if let Some(leader) = leader {
		servers.swap(0, leader);
	}

	servers
}

/// Moves a local alias to a room on a user's behalf, keeping its creator.
///
/// `user_id` is who moves the alias, not its new creator: only the server
/// user may move the admin room's. An alias stored without a creator stays
/// without one. See [`Service::set_alias_by`] for what the move replaces.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip(self))]
pub async fn move_alias_by(
	&self,
	alias: &RoomAliasId,
	room_id: &RoomId,
	user_id: &UserId,
) -> Result {
	self.map_alias(alias, room_id, user_id, None)
		.await
}

/// Maps a local alias to a room on behalf of `user_id`.
///
/// `creator` is recorded as the alias's creator; without one, whatever creator
/// is stored stays.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip(self))]
async fn map_alias(
	&self,
	alias: &RoomAliasId,
	room_id: &RoomId,
	user_id: &UserId,
	creator: Option<&UserId>,
) -> Result {
	self.check_alias_local(alias)?;

	if alias == self.services.admin.admin_alias && user_id != self.services.globals.server_user {
		return Err!(Request(Forbidden("Only the server user can set this alias")));
	}

	let left: Option<OwnedRoomId> = self
		.mapping(alias)
		.await?
		.as_ref()
		.and_then(|mapping| mapping.deserialized().ok());

	let txn = left
		.as_deref()
		.filter(|&left| left != room_id)
		.into_iter()
		.chain(once(room_id))
		.try_stream()
		.try_fold(self.services.db.txn(), |txn, room_id| self.unlist(txn, alias, room_id))
		.await?;

	// Taken after the reads, so nothing is awaited while the count is held.
	let count = self.services.globals.next_count();

	let localpart = alias.alias().as_bytes();
	let key = serialize_key((room_id, *count))?;
	let creator = creator.map(|creator| (&self.db.alias_userid, localpart, creator.as_bytes()));

	[
		(&self.db.alias_roomid, localpart, room_id.as_bytes()),
		(&self.db.aliasid_alias, key.as_slice(), alias.as_bytes()),
	]
	.into_iter()
	.chain(creator)
	.fold(txn, |mut txn, (map, key, val)| {
		txn.insert_raw(map, key, val);
		txn
	})
	.execute();

	Ok(())
}

/// Queues the removal of every row listing an alias under a room.
///
/// A row's key carries the counter it was written under, so its rows are
/// found by value; deleting the prefix would take the room's other aliases. If
/// the scan fails, the caller abandons the transaction.
#[implement(Service)]
#[tracing::instrument(skip(self, txn), level = "trace")]
async fn unlist(&self, txn: Txn, alias: &RoomAliasId, room_id: &RoomId) -> Result<Txn> {
	let prefix = (room_id, Interfix);

	self.db
		.aliasid_alias
		.stream_prefix_raw(&prefix)
		.ready_try_filter_map(|(key, stored)| Ok(stored.eq(alias.as_bytes()).then_some(key)))
		.ready_try_fold(txn, |mut txn, key| {
			txn.del_raw(&self.db.aliasid_alias, key);
			Ok(txn)
		})
		.await
}

/// Returns a room's local aliases, each failed read in its place.
///
/// An alias is listed only while it maps to the room: older versions left a row
/// under each room an alias moved from. An alias row that does not decode, or an
/// alias whose room cannot be read, yields its error where the alias would be,
/// so a caller resolving every alias sees the failure;
/// [`Service::local_aliases_for_room`] skips such rows.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub fn try_local_aliases_for_room<'a>(
	&'a self,
	room_id: &'a RoomId,
) -> impl Stream<Item = Result<&'a RoomAliasId>> + Send + 'a {
	let prefix = (room_id, Interfix);

	self.db
		.aliasid_alias
		.stream_prefix(&prefix)
		.map_ok(|(_, alias): (Ignore, &RoomAliasId)| alias)
		.try_filter_map(move |alias| self.mapped(alias, room_id))
}

/// Passes an alias through while it maps to a room.
///
/// Older versions left a listing row under each room an alias moved from, so a
/// row alone does not show where its alias resolves.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "trace")]
async fn mapped<'a>(
	&self,
	alias: &'a RoomAliasId,
	room_id: &RoomId,
) -> Result<Option<&'a RoomAliasId>> {
	let alias = self
		.mapping(alias)
		.await?
		.is_some_and(|mapping| mapping.eq(room_id.as_bytes()))
		.then_some(alias);

	Ok(alias)
}

/// Reads the stored room of a local alias, undecoded.
///
/// Only a missing row is `None`, so a failed read never passes for a free
/// alias.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "trace")]
async fn mapping(&self, alias: &RoomAliasId) -> Result<Option<Handle<'_>>> {
	self.db
		.alias_roomid
		.get(alias.alias())
		.await
		.present()
}

/// Maps a failed alias query to the error its client is answered with.
///
/// The IP range denylist refusing the server's name or its route answers as
/// forbidden, like this server's other refusals to contact a remote. A server
/// that cannot be reached, an answer that cannot be used and a request that
/// could not be built read as a gateway error, a timeout included, because a
/// 504 has clients repeat a join that already waited it out. A remote's 404
/// with a JSON body is taken as the alias's absence on its status alone,
/// unless we relay a different errcode to the client; any other remote
/// answer, a non-JSON 404 included, a local refusal and a shutdown pass
/// through unchanged.
///
/// For an alias naming another server, `Error::Err` comes only from the
/// resolver, for a failed address lookup, and from a query that ran out of
/// time.
fn gateway_error(server: &ServerName, error: Error) -> Error {
	match error {
		| Error::Federation(..) if answers_absent(&error) => {
			debug!(%server, %error, "Alias query answered with a 404.");

			err!(Request(NotFound("Room with alias not found.")))
		},
		| Error::DeniedDestination(_) => {
			debug_warn!(%server, %error, "Alias query refused by the IP range denylist.");

			err!(Request(Forbidden(
				"This server's configuration does not permit contacting {server}."
			)))
		},
		| Error::Reqwest(_)
		| Error::Err(_)
		| Error::BadServerResponse(_)
		| Error::ResponseTooLarge(_) => {
			warn!(%server, %error, "Alias query failed without a usable answer.");

			err!(Request(ConnectionFailed("Failed to fetch alias from {server}.")))
		},
		| _ => error,
	}
}

/// Whether a remote's answer says the alias does not exist.
///
/// That is a 404 with a JSON body, unless we relay a different errcode to the
/// client, which keeps its own meaning. A non-JSON 404 may come from a proxy
/// and says nothing about the alias.
fn answers_absent(error: &Error) -> bool {
	let Error::Federation(_, remote) = error else {
		return false;
	};

	remote.status_code == StatusCode::NOT_FOUND
		&& !matches!(remote.body, ErrorBody::NotJson { .. })
		&& matches!(error.client_body().kind, ErrorKind::NotFound | ErrorKind::Unknown)
}
