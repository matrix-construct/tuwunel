//! Persistent indexes derived from room membership state.
//!
//! The service maintains paired user-to-room and room-to-user membership rows,
//! aggregate counts, participating-server indexes, and cached stripped state.
//! Read helpers expose point queries and cursor-backed streams over those
//! derived indexes.

mod copies;
mod share;
#[cfg(test)]
mod tests;
mod update;
mod via;

use std::{
	collections::{BTreeMap, HashMap},
	convert::identity,
	sync::{Arc, RwLock},
};

use futures::{
	FutureExt, Stream, StreamExt, TryStreamExt,
	future::{join5, ready},
	pin_mut,
	stream::{empty, select},
};
use ruma::{
	OwnedEventId, OwnedRoomId, OwnedServerName, OwnedUserId, RoomId, ServerName, UserId,
	events::{AnyStrippedStateEvent, AnySyncStateEvent, room::member::MembershipState},
	serde::Raw,
};
use tuwunel_core::{
	Err, Result, at, debug_warn, err, extract_variant, implement, trace,
	utils::{
		self, BoolExt,
		result::NotFound,
		stream::{BroadbandExt, IterStream, ReadyExt, TryIgnore},
	},
	warn,
};
use tuwunel_database::{
	Deserialized, Ignore, IgnoreAll, Interfix, Map, SEP, deserialize_from_slice,
};
use tuwunel_matrix::{Event, Pdu};
use update::EMPTY_INVITE_STATE;
/// Input types for applying membership-cache transitions.
///
/// The update descriptor owns event data while borrowing the affected user and
/// room identifiers. Optional stripped state accompanies invite and knock
/// transitions.
pub use update::{MembershipUpdate, StrippedRoomState};
pub(crate) use update::{Prepared, Staged};

/// Reads the sender of a stored invite from the invitee's own member event.
pub use self::share::invite_sender;
use crate::appservice::RegistrationInfo;
#[cfg(test)]
use crate::test_utils::Fault;

/// Persistent room-membership cache and derived-index service.
///
/// Paired indexes answer membership queries in either direction, while room
/// aggregates track counts and participating servers. A process-local cache
/// memoizes appservice membership decisions.
pub struct Service {
	appservice_in_room_cache: AppServiceInRoomCache,
	services: Arc<crate::services::OnceServices>,
	db: Data,

	/// Fails the read of whether a server is in a room.
	#[cfg(test)]
	pub(crate) residency: Fault,
}

struct Data {
	roomid_knockedcount: Arc<Map>,
	roomid_invitedcount: Arc<Map>,
	roomid_inviteviaservers: Arc<Map>,
	roomid_joinedcount: Arc<Map>,
	roomserverids: Arc<Map>,
	roomuserid_invitecount: Arc<Map>,
	roomuserid_joinedcount: Arc<Map>,
	roomuserid_leftcount: Arc<Map>,
	roomuserid_knockedcount: Arc<Map>,
	roomuseroncejoinedids: Arc<Map>,
	serverroomids: Arc<Map>,
	userroomid_invitestate: Arc<Map>,
	userroomid_joinedcount: Arc<Map>,
	userroomid_leftstate: Arc<Map>,
	userroomid_knockedstate: Arc<Map>,
}

type AppServiceInRoomCache = RwLock<AppServiceMemo>;
type AppServiceRooms = HashMap<OwnedRoomId, BTreeMap<String, bool>>;
type StrippedState = Vec<Raw<AnyStrippedStateEvent>>;
type StrippedStateEventItem = (OwnedRoomId, StrippedState);
type SyncStateEventItem = (OwnedRoomId, Vec<Raw<AnySyncStateEvent>>);

/// Caches appservice participation answers by room and then registration.
///
/// A lookup records the generation before it reads membership, and caches its
/// answer only if the generation still matches. Every invalidation advances
/// the generation, so an answer read before a membership change cannot outlive
/// that change's invalidation.
#[derive(Default)]
struct AppServiceMemo {
	rooms: AppServiceRooms,
	generation: u64,
}

/// One user's membership rows in a room being deleted.
///
/// Both rows go in the write that settles whether the room counts as forgotten.
struct Erased<'a> {
	by_room: &'a Arc<Map>,
	by_user: &'a Arc<Map>,
	user_id: OwnedUserId,

	/// Whether the user once joined, so that the room counts as forgotten.
	forgets: bool,
}

/// How a user's last join of a room ended.
///
/// A forgotten room shows its former member no more than a room they never
/// joined, but a later invite has to record that it was forgotten.
#[derive(Clone, Copy, Default)]
enum JoinEnd {
	/// The user never joined, or their only join has not ended.
	#[default]
	Absent,

	/// The user forgot the room after leaving it.
	Forgotten,

	/// Stream position of the leave, kick or ban that ended the join.
	Departed(u64),
}

/// Value of the once-joined row of a user who forgot the room, once a later
/// invite or knock has removed the tombstone, or whose rows went with the room.
///
/// No departure has position zero.
const FORGOTTEN_JOIN: &[u8] = &0_u64.to_be_bytes();

// CBOR tag 10 enclosing null, reserved for forgotten membership by this codec.
const FORGOTTEN_STATE: &[u8] = b"\xCA\xF6";

impl crate::Service for Service {
	fn build(args: &crate::Args<'_>) -> Result<Arc<Self>> {
		Ok(Arc::new(Self {
			appservice_in_room_cache: RwLock::default(),
			#[cfg(test)]
			residency: Fault::default(),
			services: args.services.clone(),
			db: Data {
				roomid_knockedcount: args.db["roomid_knockedcount"].clone(),
				roomid_invitedcount: args.db["roomid_invitedcount"].clone(),
				roomid_inviteviaservers: args.db["roomid_inviteviaservers"].clone(),
				roomid_joinedcount: args.db["roomid_joinedcount"].clone(),
				roomserverids: args.db["roomserverids"].clone(),
				roomuserid_invitecount: args.db["roomuserid_invitecount"].clone(),
				roomuserid_joinedcount: args.db["roomuserid_joined"].clone(),
				roomuserid_leftcount: args.db["roomuserid_leftcount"].clone(),
				roomuserid_knockedcount: args.db["roomuserid_knockedcount"].clone(),
				roomuseroncejoinedids: args.db["roomuseroncejoinedids"].clone(),
				serverroomids: args.db["serverroomids"].clone(),
				userroomid_invitestate: args.db["userroomid_invitestate"].clone(),
				userroomid_joinedcount: args.db["userroomid_joined"].clone(),
				userroomid_leftstate: args.db["userroomid_leftstate"].clone(),
				userroomid_knockedstate: args.db["userroomid_knockedstate"].clone(),
			},
		}))
	}

	fn name(&self) -> &str { crate::service::make_name(std::module_path!()) }
}

/// Tests whether an appservice participates in a room.
///
/// As [`Service::try_appservice_in_room`], so a caller that may run alongside
/// a re-registration holds the registry's read guard across the call. Where
/// its read fails, the answer comes from the lenient
/// [`Service::appservice_in_room_uncached`] and is not memoized, so the memo
/// holds only answers read whole.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
pub async fn appservice_in_room(&self, room_id: &RoomId, appservice: &RegistrationInfo) -> bool {
	match self
		.try_appservice_in_room(room_id, appservice)
		.await
	{
		| Ok(in_room) => in_room,
		| Err(_) =>
			self.appservice_in_room_uncached(room_id, appservice)
				.await,
	}
}

/// Tests whether an appservice participates in a room, bypassing the memo.
///
/// A registration participates when its sender or a namespace-matching user is
/// joined, read from current membership. The memo is neither read nor filled,
/// so the call needs no registry guard. The read is lenient: a failed read of
/// the sender's membership counts as not joined, and a member that cannot be
/// read is skipped.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
pub async fn appservice_in_room_uncached(
	&self,
	room_id: &RoomId,
	appservice: &RegistrationInfo,
) -> bool {
	self.is_joined(&appservice.sender, room_id).await
		|| self
			.room_members(room_id)
			.ready_any(|user_id| appservice.is_user_match(user_id))
			.await
}

/// Tests whether an appservice participates in a room, returning a failed
/// read.
///
/// A registration participates when its sender or a namespace-matching user is
/// joined. Answers are memoized by room and registration, and a membership
/// change's invalidation fences every lookup that read before it, so no stale
/// answer outlives the change. Deleting a room's membership indexes does not
/// invalidate the memo.
///
/// A caller that may run alongside a re-registration must hold the appservice
/// registry's read guard across the call, since the re-registration's clear
/// relies on it; one holding a copied registration and no guard takes
/// `appservice_in_room_uncached` instead.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
pub async fn try_appservice_in_room(
	&self,
	room_id: &RoomId,
	appservice: &RegistrationInfo,
) -> Result<bool> {
	let id = &appservice.registration.id;
	let (cached, generation) = self.memoized(room_id, id);

	if let Some(cached) = cached {
		return Ok(cached);
	}

	let in_room = self
		.try_appservice_in_room_uncached(room_id, appservice)
		.await?;

	self.memoize(room_id, id, generation, in_room);

	Ok(in_room)
}

/// Reads a memoized answer, with the generation a fresh one publishes under.
///
/// Both come from one read of the memo, so an invalidation after it, however
/// soon, changes the generation the fresh answer must still match.
#[implement(Service)]
fn memoized(&self, room_id: &RoomId, id: &str) -> (Option<bool>, u64) {
	let memo = self
		.appservice_in_room_cache
		.read()
		.expect("locked");

	let cached = memo
		.rooms
		.get(room_id)
		.and_then(|ids| ids.get(id))
		.copied();

	(cached, memo.generation)
}

#[implement(Service)]
async fn try_appservice_in_room_uncached(
	&self,
	room_id: &RoomId,
	appservice: &RegistrationInfo,
) -> Result<bool> {
	if self
		.try_is_joined(&appservice.sender, room_id)
		.await?
	{
		return Ok(true);
	}

	if appservice.users.is_empty() {
		return Ok(false);
	}

	self.room_members_checked(room_id)
		.try_any(|user_id| ready(appservice.is_user_match(user_id)))
		.await
}

/// Publishes a lookup's answer, unless an invalidation has passed since the
/// lookup read `generation`.
///
/// Checking the generation and inserting under the one write guard every
/// invalidation takes keeps a lookup from repopulating an entry an
/// invalidation cleared after the lookup began.
#[implement(Service)]
fn memoize(&self, room_id: &RoomId, id: &str, generation: u64, in_room: bool) {
	let mut memo = self
		.appservice_in_room_cache
		.write()
		.expect("locked");

	if memo.generation == generation {
		memo.rooms
			.entry(room_id.into())
			.or_default()
			.insert(id.to_owned(), in_room);
	}
}

/// Returns the appservice membership cache's room count and capacity.
///
/// The first value counts room-level map entries rather than individual
/// registrations. The second reports the backing map's current allocation
/// capacity.
#[implement(Service)]
pub fn get_appservice_in_room_cache_usage(&self) -> (usize, usize) {
	let memo = self
		.appservice_in_room_cache
		.read()
		.expect("locked");

	(memo.rooms.len(), memo.rooms.capacity())
}

/// Clears every memoized appservice membership decision.
///
/// Persistent membership indexes are not changed. Later lookups that miss the
/// memo recompute and cache their answers from current joined membership, and
/// a lookup already in flight does not publish its older one.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub fn clear_appservice_in_room_cache(&self) {
	self.appservice_in_room_cache
		.write()
		.expect("locked")
		.invalidated()
		.clear();
}

/// Clears the memoized membership decisions of one appservice.
///
/// Its cached answers may not hold once its registration's namespaces change;
/// every other registration keeps its own. A lookup already in flight does not
/// publish its older answer.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip(self))]
pub fn clear_appservice_in_room_cache_for(&self, appservice_id: &str) {
	self.appservice_in_room_cache
		.write()
		.expect("locked")
		.invalidated()
		.retain(|_, appservices| {
			appservices.remove(appservice_id);
			!appservices.is_empty()
		});
}

impl AppServiceMemo {
	/// Advances the generation, then lends the answers for an invalidation to
	/// forget some of them.
	///
	/// A lookup that read the old generation then publishes nothing, so what
	/// the invalidation forgets stays forgotten until a lookup reads afresh.
	fn invalidated(&mut self) -> &mut AppServiceRooms {
		self.generation = self.generation.wrapping_add(1);
		&mut self.rooms
	}
}

/// Returns a stream of the remote servers participating in this room.
///
/// Our own server is filtered out, so the result is the federation fan-out
/// set for the room. Items borrow the database cursor and are invalid after the
/// next poll; consume or own each item before advancing. Storage errors are
/// skipped as in [`Self::room_servers`].
#[implement(Service)]
#[tracing::instrument(skip(self), level = "trace")]
pub fn remote_room_servers<'a>(
	&'a self,
	room_id: &'a RoomId,
) -> impl Stream<Item = &ServerName> + Send + 'a {
	self.room_servers(room_id)
		.ready_filter(|server| !self.services.globals.server_is_ours(server))
}

/// Streams all servers recorded as participating in a room.
///
/// Storage and key-decoding failures are skipped. Each server name borrows the
/// cursor and must be consumed or owned before the stream advances.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub fn room_servers<'a>(
	&'a self,
	room_id: &'a RoomId,
) -> impl Stream<Item = &ServerName> + Send + 'a {
	self.try_room_servers(room_id).ignore_err()
}

/// Streams all servers recorded as participating in a room, yielding each
/// failed read.
///
/// A caller that must reach every server, not most of them, stops at the first
/// error instead of acting on a partial list. Each server name borrows the
/// cursor and must be consumed or owned before the stream advances.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub fn try_room_servers<'a>(
	&'a self,
	room_id: &'a RoomId,
) -> impl Stream<Item = Result<&'a ServerName>> + Send + 'a {
	let prefix = (room_id, Interfix);
	self.db
		.roomserverids
		.keys_prefix(&prefix)
		.map_ok(|(_, server): (Ignore, &ServerName)| server)
}

/// Tests whether a server is recorded as participating in a room.
///
/// The reverse server-to-room index supplies the answer. Missing rows and
/// storage failures both return `false`.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "trace")]
pub async fn server_in_room<'a>(&'a self, server: &'a ServerName, room_id: &'a RoomId) -> bool {
	self.server_in_room_result(server, room_id)
		.await
		.unwrap_or(false)
}

/// Tests whether a server is recorded as participating in a room.
///
/// Missing rows return `false`; storage failures are preserved for callers
/// whose authority decision depends on the result.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "trace")]
pub async fn server_in_room_result<'a>(
	&'a self,
	server: &'a ServerName,
	room_id: &'a RoomId,
) -> Result<bool> {
	let key = (server, room_id);
	let row = self.db.serverroomids.qry(&key).await;

	#[cfg(test)]
	let row = self.residency.read(row);

	match row {
		| Ok(_) => Ok(true),
		| Err(error) if error.is_not_found() => Ok(false),
		| Err(error) => Err(error),
	}
}

/// Tests whether this server participates in a room.
///
/// As [`Self::server_in_room`], for our own server name.
#[implement(Service)]
pub async fn resident(&self, room_id: &RoomId) -> bool {
	self.server_in_room(self.services.globals.server_name(), room_id)
		.await
}

/// Streams all rooms recorded for a participating server.
///
/// Storage and key-decoding failures are skipped. Each room identifier borrows
/// the cursor and must be consumed or owned before the stream advances.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub fn server_rooms<'a>(
	&'a self,
	server: &'a ServerName,
) -> impl Stream<Item = &RoomId> + Send + 'a {
	let prefix = (server, Interfix);
	self.db
		.serverroomids
		.keys_prefix(&prefix)
		.ignore_err()
		.map(|(_, room_id): (Ignore, &RoomId)| room_id)
}

/// Streams each server participating in at least one known room.
///
/// Adjacent duplicate prefixes are collapsed, yielding server names in
/// ascending key order. Storage and decoding failures are skipped, and each
/// item borrows the cursor until its next poll.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub fn servers(&self) -> impl Stream<Item = &ServerName> + Send + '_ {
	self.db
		.serverroomids
		.keys()
		.ignore_err()
		.ready_scan(
			None,
			|last: &mut Option<OwnedServerName>, (server, _): (&ServerName, Ignore)| {
				let fresh = last.as_deref() != Some(server);

				if fresh {
					*last = Some(server.to_owned());
				}

				Some(fresh.then_some(server))
			},
		)
		.ready_filter_map(identity)
}

/// Tests whether a server participates in any known room.
///
/// The check stops at the first reverse-index row. Errors skipped by
/// [`Self::server_rooms`] are indistinguishable from absence.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "trace")]
pub async fn server_shares_room(&self, server: &ServerName) -> bool {
	self.server_rooms(server)
		.ready_any(|_| true)
		.await
}

/// Tests whether a server shares a joined room with a user.
///
/// The check searches rooms recorded for the server for any current user
/// join. Index errors are treated as absent rows by the underlying helpers.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "trace")]
pub async fn server_sees_user(&self, server: &ServerName, user_id: &UserId) -> bool {
	self.server_rooms(server)
		.map(ToOwned::to_owned)
		.broad_any(async |room_id| self.is_joined(user_id, &room_id).await)
		.await
}

/// Tests whether two users share a currently joined room.
///
/// The check consumes only the first intersection result. Storage or decoding
/// failures skipped by the joined-room streams can produce `false`.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "trace")]
pub async fn user_sees_user(&self, user_a: &UserId, user_b: &UserId) -> bool {
	let get_shared_rooms = self.get_shared_rooms(user_a, user_b);

	pin_mut!(get_shared_rooms);
	get_shared_rooms.next().await.is_some()
}

/// Streams rooms in which both users are currently joined.
///
/// The two key-ordered joined-room streams are intersected without
/// materializing either set. Items borrow their source database cursor and are
/// invalid after the next poll; consume or own each item before advancing. Read
/// failures are skipped by the source streams.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub fn get_shared_rooms<'a>(
	&'a self,
	user_a: &'a UserId,
	user_b: &'a UserId,
) -> impl Stream<Item = &RoomId> + Send + 'a {
	let a = self.rooms_joined(user_a);
	let b = self.rooms_joined(user_b);

	utils::set::intersection_sorted_stream2(a, b)
}

/// Streams all users currently indexed as joined to a room.
///
/// Storage and key-decoding failures are skipped. Each user identifier borrows
/// the cursor and must be consumed or owned before the stream advances.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub fn room_members<'a>(
	&'a self,
	room_id: &'a RoomId,
) -> impl Stream<Item = &UserId> + Send + 'a {
	self.room_members_checked(room_id).ignore_err()
}

/// Streams joined users within the room's exact encoded prefix.
///
/// Storage and user-key decoding failures are surfaced as error items rather
/// than dropped. User IDs borrow the cursor and must be consumed or owned
/// before advancing it.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub fn room_members_checked<'a>(
	&'a self,
	room_id: &'a RoomId,
) -> impl Stream<Item = Result<&'a UserId>> + Send + 'a {
	let prefix = (room_id, Interfix);

	self.db
		.roomuserid_joinedcount
		.keys_prefix(&prefix)
		.map_ok(|(_, user_id): (Ignore, &UserId)| user_id)
}

/// Returns the stored number of users currently joined to a room.
///
/// The aggregate is rebuilt from membership indexes by
/// [`Self::update_joined_count`]. Missing or malformed count rows return an
/// error.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "trace")]
pub async fn room_joined_count(&self, room_id: &RoomId) -> Result<u64> {
	self.db
		.roomid_joinedcount
		.get(room_id)
		.await
		.deserialized()
}

/// Returns the stored number of users currently invited to a room.
///
/// The aggregate is rebuilt from membership indexes by
/// [`Self::update_joined_count`]. Missing or malformed count rows return an
/// error.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "trace")]
pub async fn room_invited_count(&self, room_id: &RoomId) -> Result<u64> {
	self.db
		.roomid_invitedcount
		.get(room_id)
		.await
		.deserialized()
}

/// Returns the stored number of users currently knocking on a room.
///
/// The aggregate is rebuilt from membership indexes by
/// [`Self::update_joined_count`]. Missing or malformed count rows return an
/// error.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "trace")]
pub async fn room_knocked_count(&self, room_id: &RoomId) -> Result<u64> {
	self.db
		.roomid_knockedcount
		.get(room_id)
		.await
		.deserialized()
}

/// Streams active local users currently joined to a room.
///
/// Local joined users are filtered through the user service, excluding guests
/// and deactivated accounts. The stream otherwise inherits
/// [`Self::room_members`]'s cursor lifetime and error policy.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub fn active_local_users_in_room<'a>(
	&'a self,
	room_id: &'a RoomId,
) -> impl Stream<Item = &UserId> + Send + 'a {
	self.local_users_in_room(room_id)
		.filter(|user| self.services.users.is_active(user))
}

/// Streams all local users currently joined to a room.
///
/// Guest and deactivated accounts remain included. The stream otherwise
/// inherits [`Self::room_members`]'s cursor lifetime and error policy.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub fn local_users_in_room<'a>(
	&'a self,
	room_id: &'a RoomId,
) -> impl Stream<Item = &UserId> + Send + 'a {
	self.room_members(room_id)
		.ready_filter(|user| self.services.globals.user_is_local(user))
}

/// Streams local users currently invited to a room.
///
/// Remote invitees are filtered out by server name. The stream otherwise
/// inherits [`Self::room_members_invited`]'s cursor lifetime and error policy.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub fn local_users_invited_to_room<'a>(
	&'a self,
	room_id: &'a RoomId,
) -> impl Stream<Item = &UserId> + Send + 'a {
	self.room_members_invited(room_id)
		.ready_filter(|user| self.services.globals.user_is_local(user))
}

/// Tests whether local memberships permit pruning a room.
///
/// Joins, invites, and knocks always protect the room. When required,
/// departures protect it until forgotten; read failures propagate.
/// A caller that deletes the room must hold its state lock through this check
/// and the deletion.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub async fn can_prune_room(&self, room_id: &RoomId, require_forgotten: bool) -> Result<bool> {
	let prefix = (room_id, Interfix);
	let occupied = [
		&self.db.roomuserid_joinedcount,
		&self.db.roomuserid_invitecount,
		&self.db.roomuserid_knockedcount,
	]
	.into_iter()
	.stream()
	.flat_map(|map| map.keys_prefix(&prefix))
	.try_any(|(_, user): (Ignore, &UserId)| ready(self.services.globals.user_is_local(user)))
	.await?;

	if occupied || !require_forgotten {
		return Ok(!occupied);
	}

	self.db
		.roomuserid_leftcount
		.keys_prefix(&prefix)
		.try_filter(|(_, user): &(Ignore, &UserId)| {
			ready(self.services.globals.user_is_local(user))
		})
		.and_then(async |(_, user)| self.is_forgotten(user, room_id).await)
		.try_all(ready)
		.await
}

/// Streams the users who have ever joined a room.
///
/// The index is keyed by user first, so this reads the whole of it and suits
/// only an admin's query. Each user identifier borrows the cursor and must be
/// consumed or owned before the stream advances. Storage and decoding failures
/// are skipped.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub fn room_useroncejoined<'a>(
	&'a self,
	room_id: &'a RoomId,
) -> impl Stream<Item = &UserId> + Send + 'a {
	self.db
		.roomuseroncejoinedids
		.keys()
		.ignore_err()
		.ready_filter_map(move |(user_id, joined): (&UserId, &RoomId)| {
			joined.eq(room_id).then_some(user_id)
		})
}

/// Streams all users currently indexed as invited to a room.
///
/// Storage and key-decoding failures are skipped. Each user identifier borrows
/// the cursor and must be consumed or owned before the stream advances.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub fn room_members_invited<'a>(
	&'a self,
	room_id: &'a RoomId,
) -> impl Stream<Item = &UserId> + Send + 'a {
	let prefix = (room_id, Interfix);
	self.db
		.roomuserid_invitecount
		.keys_prefix(&prefix)
		.ignore_err()
		.map(|(_, user_id): (Ignore, &UserId)| user_id)
}

/// Streams all users currently indexed as knocking on a room.
///
/// Storage and key-decoding failures are skipped. Each user identifier borrows
/// the cursor and must be consumed or owned before the stream advances.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub fn room_members_knocked<'a>(
	&'a self,
	room_id: &'a RoomId,
) -> impl Stream<Item = &UserId> + Send + 'a {
	let prefix = (room_id, Interfix);
	self.db
		.roomuserid_knockedcount
		.keys_prefix(&prefix)
		.ignore_err()
		.map(|(_, user_id): (Ignore, &UserId)| user_id)
}

/// Returns the stream position last recorded for a user's current invite.
///
/// Each invite event or forced replay rewrites it. Missing rows and malformed
/// counts return an error; the optional event ID tail is ignored.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "trace")]
pub async fn get_invite_count(&self, room_id: &RoomId, user_id: &UserId) -> Result<u64> {
	let key = (room_id, user_id);
	self.db
		.roomuserid_invitecount
		.qry(&key)
		.await
		.deserialized()
		.map(|(count, _): (u64, IgnoreAll)| count)
}

/// Returns the event ID recorded for a user's current invite.
///
/// Legacy rows have no ID. Missing rows and malformed values return an error.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "trace")]
pub async fn get_invite_event(
	&self,
	room_id: &RoomId,
	user_id: &UserId,
) -> Result<Option<OwnedEventId>> {
	let key = (room_id, user_id);
	let value = self.db.roomuserid_invitecount.qry(&key).await?;
	let tail = value
		.get(size_of::<u64>()..)
		.ok_or_else(|| err!(Database("Invalid invite count prefix")))?;

	// The generic codec checks framing and full consumption only in debug.
	if let Some((&separator, event_id)) = tail.split_first()
		&& (separator != SEP || event_id.contains(&SEP))
	{
		return Err!(Database("Invalid invite event tail framing"));
	}

	value
		.deserialized()
		.map(|(_, event_id): (u64, Option<OwnedEventId>)| event_id)
}

/// Returns the stream position last recorded for a user's current knock.
///
/// Each knock event for the user rewrites it, as does a forced state replay,
/// so it neither counts knocks nor marks the first. Missing or malformed index
/// rows return an error.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "trace")]
pub async fn get_knock_count(&self, room_id: &RoomId, user_id: &UserId) -> Result<u64> {
	let key = (room_id, user_id);
	self.db
		.roomuserid_knockedcount
		.qry(&key)
		.await
		.deserialized()
}

/// Returns the stream position of a retained leave or ban.
///
/// Forgotten rooms return a missing-row error even though their departure
/// position survives for incremental sync. Storage and decoding failures are
/// propagated.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "trace")]
pub async fn get_left_count(&self, room_id: &RoomId, user_id: &UserId) -> Result<u64> {
	let count = self.get_departure_count(room_id, user_id).await?;

	if self.is_forgotten(user_id, room_id).await? {
		return Err!(Request(NotFound("Room has been forgotten")));
	}

	Ok(count)
}

/// Returns the stream position of a current departure, including forgotten rooms.
///
/// Incremental sync uses this position to deliver pending departures.
/// Forgotten departures retain their original position across state replay;
/// missing or malformed count rows return an error.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "trace")]
pub async fn get_departure_count(&self, room_id: &RoomId, user_id: &UserId) -> Result<u64> {
	let key = (room_id, user_id);

	self.db
		.roomuserid_leftcount
		.qry(&key)
		.await
		.deserialized()
}

/// Returns the stream position at which a user's last join of a room ended.
///
/// That is the leave, kick or ban of a joined user, and no later change moves
/// it, be it a ban, a declined invite or a withdrawn knock. There is none for a
/// user who never joined, whose only join has not ended, or who has since
/// forgotten the room. A caller asks separately whether the user is joined now.
///
/// # Errors
///
/// Returns a failed read, or a position that does not decode.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "trace")]
pub async fn last_join_end(&self, room_id: &RoomId, user_id: &UserId) -> Result<Option<u64>> {
	self.join_end(room_id, user_id)
		.await
		.map(|end| extract_variant!(end, JoinEnd::Departed))
}

/// Reads how a user's last join of a room ended.
///
/// The once-joined row holds a value only once a later transition has replaced
/// the departure that ended the join; until then the recorded departure is the
/// end. An empty row does not tell of departures replaced before the row held
/// values, so the latest of those reads as the end.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "trace")]
async fn join_end(&self, room_id: &RoomId, user_id: &UserId) -> Result<JoinEnd> {
	let key = (user_id, room_id);

	// Read ahead of the row: a change replacing this departure writes both at
	// once, so a row still empty afterwards leaves the join's end to it.
	let departure = self
		.get_departure_count(room_id, user_id)
		.await
		.present();

	let forgotten = self.is_forgotten(user_id, room_id).await?;
	let Some(end) = self
		.db
		.roomuseroncejoinedids
		.qry(&key)
		.await
		.present()?
	else {
		return Ok(JoinEnd::Absent);
	};

	match end.as_ref() {
		| FORGOTTEN_JOIN => Ok(JoinEnd::Forgotten),
		| _ if forgotten => Ok(JoinEnd::Forgotten),
		| [] => departure.map(|departure| {
			departure
				.map(JoinEnd::Departed)
				.unwrap_or_default()
		}),
		| _ => end.deserialized().map(JoinEnd::Departed),
	}
}

/// Tests whether a user's departure carries the forgotten marker.
///
/// Only the complete canonical marker matches; legacy state values do not.
/// Missing rows return false and storage failures propagate.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "trace")]
pub async fn is_forgotten(&self, user_id: &UserId, room_id: &RoomId) -> Result<bool> {
	let key = (user_id, room_id);

	self.db
		.userroomid_leftstate
		.qry(&key)
		.await
		.optional()
		.map(|state| state.is_some_and(|state| state.as_ref().eq(FORGOTTEN_STATE)))
}

/// Returns the stream position last recorded for a user's current join.
///
/// Every join and every forced state replay records it, except an appended
/// profile change over a position no later than the join it replaces, which
/// keeps that position. Federation ingest replays each accepted member event
/// before appending it, so a remote user's accepted profile change still moves
/// their position. A join recorded before positions were stored holds an empty value
/// that reads as zero, and the next join rewrites it, as it does a malformed
/// row. Missing or malformed rows return an error.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "trace")]
pub async fn get_joined_count(&self, room_id: &RoomId, user_id: &UserId) -> Result<u64> {
	let key = (room_id, user_id);

	self.db
		.roomuserid_joinedcount
		.qry(&key)
		.await
		.and_then(|value| {
			value
				.is_empty()
				.map_or_else(|| value.deserialized(), || Ok(0))
		})
}

/// Streams every cached membership category for a user.
///
/// Join, leave, invite, and knock indexes are combined without a global
/// ordering guarantee. Yielded room identifiers borrow their source database
/// cursor and are invalid after the next poll; consume or own each item before
/// advancing. Source-stream errors are skipped.
#[implement(Service)]
#[inline]
pub fn all_user_memberships<'a>(
	&'a self,
	user_id: &'a UserId,
) -> impl Stream<Item = (MembershipState, &RoomId)> + Send + 'a {
	self.user_memberships(user_id, None)
}

/// Streams selected cached membership categories for a user.
///
/// A missing mask selects join, leave, invite, and knock; an empty mask selects
/// none. Category streams are interleaved without a global ordering guarantee,
/// and their storage errors are skipped. Yielded room identifiers borrow their
/// source database cursor and are invalid after the next poll; consume or own
/// each item before advancing.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub fn user_memberships<'a>(
	&'a self,
	user_id: &'a UserId,
	mask: Option<&[MembershipState]>,
) -> impl Stream<Item = (MembershipState, &RoomId)> + Send + 'a {
	let joined = mask
		.is_none_or(|mask| mask.contains(&MembershipState::Join))
		.then(|| {
			self.rooms_joined(user_id)
				.map(|room_id| (MembershipState::Join, room_id))
				.left_stream()
		})
		.unwrap_or_else(|| empty().right_stream());

	let invited = mask
		.is_none_or(|mask| mask.contains(&MembershipState::Invite))
		.then(|| {
			self.rooms_invited(user_id)
				.map(|room_id| (MembershipState::Invite, room_id))
				.left_stream()
		})
		.unwrap_or_else(|| empty().right_stream());

	let knocked = mask
		.is_none_or(|mask| mask.contains(&MembershipState::Knock))
		.then(|| {
			self.rooms_knocked(user_id)
				.map(|room_id| (MembershipState::Knock, room_id))
				.left_stream()
		})
		.unwrap_or_else(|| empty().right_stream());

	let left = mask
		.is_none_or(|mask| mask.contains(&MembershipState::Leave))
		.then(|| {
			self.rooms_left(user_id)
				.map(|room_id| (MembershipState::Leave, room_id))
				.left_stream()
		})
		.unwrap_or_else(|| empty().right_stream());

	select(select(joined, left), select(invited, knocked))
}

/// Streams rooms in which a user is currently indexed as joined.
///
/// Only the user's exact encoded prefix is scanned. Storage and
/// decoding failures are skipped, and each room identifier borrows the cursor
/// until its next poll.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub fn rooms_joined<'a>(
	&'a self,
	user_id: &'a UserId,
) -> impl Stream<Item = &RoomId> + Send + 'a {
	let prefix = (user_id, Interfix);
	self.db
		.userroomid_joinedcount
		.keys_prefix(&prefix)
		.ignore_err()
		.map(|(_, room_id): (Ignore, &RoomId)| room_id)
}

/// Streams joined rooms within the user's exact encoded prefix.
///
/// Storage and room-key decoding failures are surfaced as error items rather
/// than dropped. Room IDs borrow the cursor and must be consumed or owned
/// before advancing it.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "trace")]
pub fn rooms_joined_checked<'a>(
	&'a self,
	user_id: &'a UserId,
) -> impl Stream<Item = Result<&'a RoomId>> + Send + 'a {
	let prefix = (user_id, Interfix);

	self.db
		.userroomid_joinedcount
		.keys_prefix(&prefix)
		.map_ok(|(_, room_id): (Ignore, &RoomId)| room_id)
}

/// Streams rooms in which a user is currently indexed as invited.
///
/// Only the user's exact encoded prefix is scanned. Storage and
/// decoding failures are skipped, and each room identifier borrows the cursor
/// until its next poll.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub fn rooms_invited<'a>(
	&'a self,
	user_id: &'a UserId,
) -> impl Stream<Item = &RoomId> + Send + 'a {
	let prefix = (user_id, Interfix);
	self.db
		.userroomid_invitestate
		.keys_prefix(&prefix)
		.ignore_err()
		.map(|(_, room_id): (Ignore, &RoomId)| room_id)
}

/// Streams rooms in which a user is currently indexed as knocking.
///
/// Only the user's exact encoded prefix is scanned. Storage and
/// decoding failures are skipped, and each room identifier borrows the cursor
/// until its next poll.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub fn rooms_knocked<'a>(
	&'a self,
	user_id: &'a UserId,
) -> impl Stream<Item = &RoomId> + Send + 'a {
	let prefix = (user_id, Interfix);
	self.db
		.userroomid_knockedstate
		.keys_prefix(&prefix)
		.ignore_err()
		.map(|(_, room_id): (Ignore, &RoomId)| room_id)
}

/// Streams rooms for which a user's leave state is retained.
///
/// Forgotten rooms are filtered by their marker value. Storage and
/// decoding failures are skipped, and each room identifier borrows the cursor
/// until its next poll.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub fn rooms_left<'a>(&'a self, user_id: &'a UserId) -> impl Stream<Item = &RoomId> + Send + 'a {
	self.retained_left_rows(user_id).map(at!(0))
}

#[implement(Service)]
fn retained_left_rows<'a>(
	&'a self,
	user_id: &'a UserId,
) -> impl Stream<Item = (&RoomId, &[u8])> + Send + 'a {
	let prefix = (user_id, Interfix);

	self.db
		.userroomid_leftstate
		.stream_prefix_raw(&prefix)
		.ignore_err()
		.ready_filter(|(_, state)| *state != FORGOTTEN_STATE)
		.map(|(key, state)| {
			deserialize_from_slice(key).map(|(_, room_id): (Ignore, &RoomId)| (room_id, state))
		})
		.ignore_err()
}

/// Streams rooms with departure evidence, including forgotten rooms.
///
/// Incremental sync checks each room's departure position before emitting it.
/// Identifiers borrow the cursor until its next poll; storage and key-decoding
/// failures are skipped.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub fn rooms_departed<'a>(
	&'a self,
	user_id: &'a UserId,
) -> impl Stream<Item = &RoomId> + Send + 'a {
	let prefix = (user_id, Interfix);
	self.db
		.userroomid_leftstate
		.keys_prefix(&prefix)
		.ignore_err()
		.map(|(_, room_id): (Ignore, &RoomId)| room_id)
}

/// Streams stored stripped state for a user's current invitations.
///
/// Each item owns its room identifier and decoded state vector. Storage,
/// key-decoding, and state-deserialization failures are skipped.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub fn rooms_invited_state<'a>(
	&'a self,
	user_id: &'a UserId,
) -> impl Stream<Item = StrippedStateEventItem> + Send + 'a {
	type KeyVal<'a> = (Key<'a>, Raw<Vec<AnyStrippedStateEvent>>);
	type Key<'a> = (&'a UserId, &'a RoomId);

	let prefix = (user_id, Interfix);
	self.db
		.userroomid_invitestate
		.stream_prefix(&prefix)
		.ignore_err()
		.map(|((_, room_id), state): KeyVal<'_>| (room_id.to_owned(), state))
		.map(|(room_id, state)| Ok((room_id, state.deserialize_as_unchecked()?)))
		.ignore_err()
}

/// Streams stored stripped state for a user's current knocks.
///
/// Each item owns its room identifier and decoded state vector, read as
/// [`Self::knock_state`] reads it. Storage, key-decoding, and
/// state-deserialization failures are skipped.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "trace")]
pub fn rooms_knocked_state<'a>(
	&'a self,
	user_id: &'a UserId,
) -> impl Stream<Item = StrippedStateEventItem> + Send + 'a {
	type KeyVal<'a> = (Key<'a>, Raw<Vec<AnyStrippedStateEvent>>);
	type Key<'a> = (&'a UserId, &'a RoomId);

	let prefix = (user_id, Interfix);
	self.db
		.userroomid_knockedstate
		.stream_prefix(&prefix)
		.ignore_err()
		.map(|((_, room_id), state): KeyVal<'_>| (room_id.to_owned(), state))
		.map(|(room_id, state)| Ok((room_id, state.deserialize_as_unchecked()?)))
		.ignore_err()
		.map(move |(room_id, state)| (room_id, without_superseded_membership(state, user_id)))
}

/// Streams stored state for rooms a user has left but not forgotten.
///
/// Both native state arrays and compatible single-event rows are accepted.
/// Storage and key-decoding failures are skipped, while unusable state values
/// yield an empty event vector for their room.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub fn rooms_left_state<'a>(
	&'a self,
	user_id: &'a UserId,
) -> impl Stream<Item = SyncStateEventItem> + Send + 'a {
	self.retained_left_rows(user_id)
		.map(|(room_id, state)| {
			deserialize_from_slice(state)
				.map(|state: Raw<Vec<AnySyncStateEvent>>| (room_id.to_owned(), state))
		})
		.ignore_err()
		.map(|(room_id, state)| {
			let state = state_events(&room_id, &state);

			(room_id, state)
		})
}

/// Returns the stripped state stored for a user's current invitation.
///
/// The value is decoded as an array of stripped state events. Missing rows,
/// storage failures, and malformed state return an error.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "trace")]
pub async fn invite_state(
	&self,
	user_id: &UserId,
	room_id: &RoomId,
) -> Result<Vec<Raw<AnyStrippedStateEvent>>> {
	let key = (user_id, room_id);
	self.db
		.userroomid_invitestate
		.qry(&key)
		.await
		.deserialized()
		.and_then(|val: Raw<Vec<AnyStrippedStateEvent>>| {
			val.deserialize_as_unchecked().map_err(Into::into)
		})
}

/// Whether the user's stored invite carries any stripped state.
///
/// The row is probed raw rather than decoded through [`Self::invite_state`], so
/// no stripped state is materialized to answer it. A failed read is an error
/// rather than an absent row.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "trace")]
pub async fn has_invite_state(&self, user_id: &UserId, room_id: &RoomId) -> Result<bool> {
	let key = (user_id, room_id);

	self.db
		.userroomid_invitestate
		.qry(&key)
		.await
		.optional()
		.map(|state| state.is_some_and(|state| state.len() > EMPTY_INVITE_STATE.len()))
}

/// Returns the stripped state stored for a user's current knock.
///
/// The value is decoded as an array of stripped state events, keeping only the
/// last of the user's own member events, which is the knock. Missing rows,
/// storage failures, and malformed state return an error.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "trace")]
pub async fn knock_state(
	&self,
	user_id: &UserId,
	room_id: &RoomId,
) -> Result<Vec<Raw<AnyStrippedStateEvent>>> {
	let key = (user_id, room_id);

	self.db
		.userroomid_knockedstate
		.qry(&key)
		.await
		.deserialized()
		.and_then(|val: Raw<Vec<AnyStrippedStateEvent>>| {
			val.deserialize_as_unchecked().map_err(Into::into)
		})
		.map(|state| without_superseded_membership(state, user_id))
}

/// Drops all but the last of the user's member events from a knock summary.
///
/// A summary stored by an earlier version can carry the user's superseded
/// membership ahead of the knock, and a client reads the first one it finds.
fn without_superseded_membership(state: StrippedState, user_id: &UserId) -> StrippedState {
	let own_member = |event: &Raw<AnyStrippedStateEvent>| {
		let field = |key| event.get_field::<&str>(key).ok().flatten();

		field("type") == Some("m.room.member") && field("state_key") == Some(user_id.as_str())
	};

	let last = state.iter().rposition(own_member);

	state
		.into_iter()
		.enumerate()
		.filter(|(i, event)| Some(*i) == last || !own_member(event))
		.map(at!(1))
		.collect()
}

/// Infers a user's cached membership state for one room.
///
/// Current indexes take precedence in join, leave, knock, then invite order.
/// When none exists, a once-joined marker is reported as `Ban`; no marker
/// returns `None`. Read failures from the boolean probes are treated as
/// absence.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "trace")]
pub async fn user_membership(
	&self,
	user_id: &UserId,
	room_id: &RoomId,
) -> Option<MembershipState> {
	let states = join5(
		self.is_joined(user_id, room_id),
		self.is_left(user_id, room_id),
		self.is_knocked(user_id, room_id),
		self.is_invited(user_id, room_id),
		self.once_joined(user_id, room_id),
	)
	.await;

	match states {
		| (true, ..) => Some(MembershipState::Join),
		| (_, true, ..) => Some(MembershipState::Leave),
		| (_, _, true, ..) => Some(MembershipState::Knock),
		| (_, _, _, true, ..) => Some(MembershipState::Invite),
		| (false, false, false, false, true) => Some(MembershipState::Ban),
		| _ => None,
	}
}

/// Tests whether a user has ever been marked as joined to a room.
///
/// The durable marker survives later membership transitions and explicit
/// forget operations, whatever value its row holds. Missing rows and storage
/// failures both return `false`.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub async fn once_joined(&self, user_id: &UserId, room_id: &RoomId) -> bool {
	let key = (user_id, room_id);
	self.db.roomuseroncejoinedids.contains(&key).await
}

/// Tests whether a user has ever been marked as joined to a room.
///
/// A missing row returns `false`; any other read error propagates.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "trace")]
pub async fn try_once_joined(&self, user_id: &UserId, room_id: &RoomId) -> Result<bool> {
	let key = (user_id, room_id);

	self.db
		.roomuseroncejoinedids
		.try_contains(&key)
		.await
}

/// Tests whether a user is currently joined to any of the given rooms.
///
/// The rooms are probed concurrently and the first joined room decides the
/// answer; an empty set of rooms answers `false`. A probe that fails counts
/// as not joined, as it does for [`Self::is_joined`].
#[implement(Service)]
#[tracing::instrument(skip(self, room_ids), level = "trace")]
pub async fn is_joined_any<'a, Rooms>(&self, user_id: &UserId, room_ids: Rooms) -> bool
where
	Rooms: IntoIterator<Item = &'a RoomId> + Send,
	Rooms::IntoIter: Send,
{
	room_ids
		.into_iter()
		.stream()
		.broad_any(|room_id| self.is_joined(user_id, room_id))
		.await
}

/// Tests whether a user is currently indexed as joined to a room.
///
/// The user-to-room join index supplies the answer. Missing rows and storage
/// failures both return `false`.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "trace")]
pub async fn is_joined<'a>(&'a self, user_id: &'a UserId, room_id: &'a RoomId) -> bool {
	let key = (user_id, room_id);

	self.db
		.userroomid_joinedcount
		.contains(&key)
		.await
}

/// Tests whether a user is indexed as joined to a room, returning a failed read
/// as an error.
///
/// Only a missing row returns `false`.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "trace")]
pub async fn try_is_joined(&self, user_id: &UserId, room_id: &RoomId) -> Result<bool> {
	let key = (user_id, room_id);

	self.db
		.userroomid_joinedcount
		.try_contains(&key)
		.await
}

/// Tests whether a user is currently indexed as knocking on a room.
///
/// The stored knock-state row supplies the answer. Missing rows and storage
/// failures both return `false`.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "trace")]
pub async fn is_knocked<'a>(&'a self, user_id: &'a UserId, room_id: &'a RoomId) -> bool {
	let key = (user_id, room_id);
	self.db
		.userroomid_knockedstate
		.contains(&key)
		.await
}

/// Tests whether a user is currently indexed as invited to a room.
///
/// The stored invite-state row supplies the answer. Missing rows and storage
/// failures both return `false`.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "trace")]
pub async fn is_invited(&self, user_id: &UserId, room_id: &RoomId) -> bool {
	let key = (user_id, room_id);

	self.db
		.userroomid_invitestate
		.contains(&key)
		.await
}

/// Tests whether a user is indexed as invited to a room, returning a failed read
/// as an error.
///
/// Only a missing row returns `false`.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "trace")]
pub async fn try_is_invited(&self, user_id: &UserId, room_id: &RoomId) -> Result<bool> {
	let key = (user_id, room_id);

	self.db
		.userroomid_invitestate
		.try_contains(&key)
		.await
}

/// Tests whether a user's leave state is currently retained for a room.
///
/// Explicitly forgotten rooms carry a marker and return `false`. Missing rows and
/// storage failures are otherwise indistinguishable.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "trace")]
pub async fn is_left(&self, user_id: &UserId, room_id: &RoomId) -> bool {
	let key = (user_id, room_id);

	self.db
		.userroomid_leftstate
		.qry(&key)
		.await
		.is_ok_and(|state| state.as_ref().ne(FORGOTTEN_STATE))
}

/// Deletes a room's aggregate and paired membership indexes.
///
/// Aggregate rows and every paired index row found during enumeration are
/// deleted in one database transaction. Local users' leave rows survive unless
/// `force` is true, while remote leave rows are always removed. Once-joined
/// markers survive, and those of the local users whose rows are deleted record
/// the room as forgotten. If the room returns, neither an old departure nor a
/// declined invite then admits these users to it. Appservice
/// membership-cache entries are untouched. Storage errors encountered during
/// the enumeration of the rows are skipped and can leave index rows behind.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "trace")]
pub async fn delete_room_join_counts(&self, room_id: &RoomId, force: bool) -> Result {
	let prefix = (room_id, Interfix);
	let mut txn = self.services.db.txn();

	txn.del_raw(&self.db.roomid_knockedcount, room_id);

	txn.del_raw(&self.db.roomid_invitedcount, room_id);

	txn.del_raw(&self.db.roomid_inviteviaservers, room_id);

	txn.del_raw(&self.db.roomid_joinedcount, room_id);

	self.db
		.roomserverids
		.keys_prefix(&prefix)
		.ignore_err()
		.ready_for_each(|key: (&RoomId, &ServerName)| {
			trace!("Removing key: {key:?}");
			txn.del(&self.db.roomserverids, key);

			let reverse_key = (key.1, key.0);

			trace!("Removing reverse key: {reverse_key:?}");
			txn.del(&self.db.serverroomids, reverse_key);
		})
		.await;

	let txn = self
		.erased_members(room_id, force)
		.ready_fold(txn, |mut txn, Erased { by_room, by_user, user_id, forgets }| {
			trace!(%user_id, "Removing membership rows");
			txn.del(by_room, (room_id, &user_id));
			txn.del(by_user, (&user_id, room_id));

			if forgets {
				txn.put_raw(&self.db.roomuseroncejoinedids, (&user_id, room_id), FORGOTTEN_JOIN);
			}

			txn
		})
		.await;

	txn.execute();

	Ok(())
}

/// Streams the membership rows a room's deletion removes.
///
/// A local user's leave rows go only under `force`. Each row's user is judged
/// here, so that the write that removes the row also settles what the user may
/// read should the room return.
#[implement(Service)]
fn erased_members<'a>(
	&'a self,
	room_id: &'a RoomId,
	force: bool,
) -> impl Stream<Item = Erased<'a>> + Send + 'a {
	let db = &self.db;
	let indexes = [
		(&db.roomuserid_invitecount, &db.userroomid_invitestate, true),
		(&db.roomuserid_joinedcount, &db.userroomid_joinedcount, true),
		(&db.roomuserid_knockedcount, &db.userroomid_knockedstate, true),
		(&db.roomuserid_leftcount, &db.userroomid_leftstate, force),
	];

	let is_local = |user_id: &UserId| self.services.globals.user_is_local(user_id);

	indexes
		.into_iter()
		.stream()
		.flat_map(move |(by_room, by_user, include_local)| {
			by_room
				.keys_prefix(&(room_id, Interfix))
				.ignore_err()
				.map(|(_, user_id): (Ignore, &UserId)| user_id)
				.ready_filter(move |user_id| include_local || !is_local(user_id))
				.map(move |user_id| (by_room, by_user, user_id.to_owned()))
		})
		.broad_then(move |(by_room, by_user, user_id)| {
			self.may_have_joined(room_id, user_id)
				.map(move |(user_id, forgets)| Erased { by_room, by_user, user_id, forgets })
		})
}

/// Returns the user and whether they are local and may have joined the room.
///
/// A failed read counts as a join, so that the deletion then records the room
/// as forgotten and never leaves a readable end behind.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "trace")]
async fn may_have_joined(&self, room_id: &RoomId, user_id: OwnedUserId) -> (OwnedUserId, bool) {
	let joined = self.services.globals.user_is_local(&user_id)
		&& self
			.try_once_joined(&user_id, room_id)
			.map(|joined| joined.unwrap_or(true))
			.await;

	(user_id, joined)
}

/// Normalizes either supported cached leave-state representation.
///
/// Imported databases can contain one leave event where this service writes an
/// array of state events. Both shapes are read without rewriting the row, and
/// malformed values are logged before producing an empty vector.
fn state_events(
	room_id: &RoomId,
	state: &Raw<Vec<AnySyncStateEvent>>,
) -> Vec<Raw<AnySyncStateEvent>> {
	match state.json().get().trim_start().as_bytes().first() {
		| Some(b'[') => state
			.deserialize_as_unchecked()
			.inspect_err(
				|e| debug_warn!(%room_id, error = %e, "Unusable cached membership state"),
			)
			.unwrap_or_default(),

		// A foreign row holds the leave event alone; lift it into the array shape.
		| Some(b'{') => state
			.deserialize_as_unchecked()
			.map(|event: Pdu| [event.into_format()].into())
			.inspect_err(|e| debug_warn!(%room_id, error = %e, "Unusable cached leave event"))
			.unwrap_or_default(),

		| _ => Vec::new(),
	}
}
