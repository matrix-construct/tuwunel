//! Builds the accounts and rooms the workloads use before the clock starts.

use std::time::Instant;

use futures::{TryFutureExt, TryStreamExt};
use serde_json::json;
use tuwunel_core::{
	Result,
	ruma::{
		OwnedEventId, OwnedRoomId, OwnedUserId, RoomId, RoomVersionId, UserId,
		events::room::{
			create::RoomCreateEventContent,
			join_rules::{JoinRule, RoomJoinRulesEventContent},
			member::{MembershipState, RoomMemberEventContent},
			power_levels::RoomPowerLevelsEventContent,
			redaction::RoomRedactionEventContent,
		},
	},
	utils::stream::{IterStream, TryReadyExt},
};
use tuwunel_matrix::pdu::PduBuilder;
use tuwunel_service::Services;

use crate::client::{Client, register};

/// Every fixture account's password; nothing logs in with it.
const PASSWORD: &str = "append-bench-password";

/// The quiet client's access token; the server requires 32 characters or more.
const QUIET_TOKEN: &str = "append-bench-quiet-sync-access-token";

/// The quiet user's client, with the user's id and the room it is alone in.
///
/// A workload that writes to that room as the user while the client syncs
/// needs both ids.
pub(crate) struct Quiet<'a> {
	pub(crate) client: Client<'a>,
	pub(crate) user_id: OwnedUserId,
	pub(crate) room_id: OwnedRoomId,
}

/// One timed append: its event, and when it asked for the room's state lock,
/// held it, and returned.
pub(crate) struct Appended {
	pub(crate) event_id: OwnedEventId,
	pub(crate) asked: Instant,
	pub(crate) started: Instant,
	pub(crate) returned: Instant,
}

/// One timed append's count, and when it started and returned.
///
/// The count is the event's sequence number, so it tells the event's own
/// permit from the others.
pub(crate) struct Counted {
	pub(crate) count: u64,
	pub(crate) started: Instant,
	pub(crate) returned: Instant,
}

/// Creates an active local account named `localpart`.
///
/// The account has no device or access token; a client that sends requests is
/// registered with `register` instead.
pub(crate) async fn create_user(services: &Services, localpart: &str) -> Result<OwnedUserId> {
	let user_id = UserId::parse_with_server_name(localpart, services.globals.server_name())?;

	services
		.users
		.create(&user_id, Some(PASSWORD), None)
		.await?;

	Ok(user_id)
}

/// Registers a user alone in a private room of its own.
///
/// The room's creation is in the user's first sync; no workload event reaches
/// the user, so every incremental sync after it is empty.
pub(crate) async fn quiet_client<'a>(
	services: &'a Services,
	base: &'a str,
) -> Result<Client<'a>> {
	quiet_room(services, base)
		.map_ok(|quiet| quiet.client)
		.await
}

/// Registers the quiet user alone in a private room of its own, and returns
/// its client beside its id and the room's.
///
/// The room's creation is in the user's first sync.
pub(crate) async fn quiet_room<'a>(services: &'a Services, base: &'a str) -> Result<Quiet<'a>> {
	let user_id = register(services, "quiet", QUIET_TOKEN).await?;
	let client = Client { services, base, token: QUIET_TOKEN };
	let room_id = client
		.create_room(&json!({ "preset": "private_chat" }))
		.await?;

	Ok(Quiet { client, user_id, room_id })
}

/// Creates a public version 11 room whose only member is `creator`.
///
/// The creator holds power level 100, so it may send any state the
/// workloads send.
pub(crate) async fn create_room(services: &Services, creator: &UserId) -> Result<OwnedRoomId> {
	create_room_with(services, creator, RoomCreateEventContent::new_v11()).await
}

/// Creates a public room as `create_room` does, its create event's content
/// taken from `create`.
///
/// The room's version is 11 whatever `create` names.
pub(crate) async fn create_room_with(
	services: &Services,
	creator: &UserId,
	create: RoomCreateEventContent,
) -> Result<OwnedRoomId> {
	let room_id = RoomId::new_v1(services.globals.server_name());
	let create = RoomCreateEventContent {
		room_version: RoomVersionId::V11,
		..create
	};

	let power_levels = RoomPowerLevelsEventContent {
		users: [(creator.to_owned(), 100.into())].into(),
		..Default::default()
	};

	let builders = [
		PduBuilder::state(String::new(), &create),
		PduBuilder::state(creator.as_str(), &RoomMemberEventContent::new(MembershipState::Join)),
		PduBuilder::state(String::new(), &power_levels),
		PduBuilder::state(String::new(), &RoomJoinRulesEventContent::new(JoinRule::Public)),
	];

	services
		.short
		.get_or_create_shortroomid(&room_id)
		.await?;

	builders
		.try_stream()
		.and_then(|builder| append_event(services, &room_id, creator, builder))
		.ready_try_for_each(|_| Ok(()))
		.await?;

	Ok(room_id)
}

/// Joins each of `users` to the room, in order.
///
/// The first failed append stops the joins; those before it stay.
pub(crate) async fn join_room<Users, User>(
	services: &Services,
	room_id: &RoomId,
	users: Users,
) -> Result
where
	Users: IntoIterator<Item = User> + Send,
	Users::IntoIter: Send,
	User: AsRef<UserId> + Send,
{
	users
		.into_iter()
		.try_stream()
		.and_then(async |user| {
			let user = user.as_ref();
			let member = RoomMemberEventContent::new(MembershipState::Join);

			append_event(services, room_id, user, PduBuilder::state(user.as_str(), &member)).await
		})
		.ready_try_for_each(|_| Ok(()))
		.await
}

/// Builds and appends one event under the room's state lock.
pub(crate) async fn append_event(
	services: &Services,
	room_id: &RoomId,
	sender: &UserId,
	builder: PduBuilder,
) -> Result<OwnedEventId> {
	timed_append(services, room_id, sender, builder)
		.map_ok(|appended| appended.event_id)
		.await
}

/// Appends one event as `timed_append` does, then reads its count.
///
/// The read follows the append's return, outside its clock.
#[tracing::instrument(level = "trace", skip_all)]
pub(crate) async fn counted_append(
	services: &Services,
	room_id: &RoomId,
	sender: &UserId,
	builder: PduBuilder,
) -> Result<Counted> {
	let Appended { event_id, started, returned, .. } =
		timed_append(services, room_id, sender, builder).await?;

	let count = services
		.timeline
		.get_pdu_id(&event_id)
		.map_ok(|pdu_id| pdu_id.pdu_count().into_unsigned())
		.await?;

	Ok(Counted { count, started, returned })
}

/// Builds and appends one event under the room's state lock, timing the append
/// apart from the wait for the lock.
///
/// The append's clock starts once the lock is held, so its latency is the
/// `build_and_append_pdu` call alone.
pub(crate) async fn timed_append(
	services: &Services,
	room_id: &RoomId,
	sender: &UserId,
	builder: PduBuilder,
) -> Result<Appended> {
	let asked = Instant::now();
	let state_lock = services.state.mutex.lock(room_id).await;
	let started = Instant::now();
	let event_id = services
		.timeline
		.build_and_append_pdu(builder, sender, room_id, &state_lock)
		.await?;

	let returned = Instant::now();

	Ok(Appended { event_id, asked, started, returned })
}

/// Builds a room redaction event.
///
/// Both the content's `redacts` and the event's top-level `redacts` carry
/// `target`.
pub(crate) fn redaction(target: OwnedEventId) -> PduBuilder {
	let content = RoomRedactionEventContent::new_v11(target);
	let builder = PduBuilder::timeline(&content);

	PduBuilder { redacts: content.redacts, ..builder }
}
