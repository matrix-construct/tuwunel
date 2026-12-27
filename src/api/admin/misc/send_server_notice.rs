use axum::extract::State;
use futures::{FutureExt, StreamExt, TryFutureExt, TryStreamExt, future::ready};
use ruma::{
	DeviceId, OwnedEventId, OwnedRoomId, RoomId, TransactionId, UserId,
	events::{
		room::{
			guest_access::{GuestAccess, RoomGuestAccessEventContent},
			history_visibility::{HistoryVisibility, RoomHistoryVisibilityEventContent},
			join_rules::{JoinRule, RoomJoinRulesEventContent},
			member::{MembershipState, RoomMemberEventContent},
			message::RoomMessageEventContent,
			name::RoomNameEventContent,
			pinned_events::RoomPinnedEventsEventContent,
			power_levels::RoomPowerLevelsEventContent,
		},
		tag::TagName,
	},
	serde::Raw,
};
use synapse_admin_api::server_notices::send::{
	by_txn::{self, Request as TxnRequest},
	v1::{self, Response},
};
use tuwunel_api_client::{notice_create_event, room_is_notice};
use tuwunel_core::{
	Err, Result, err,
	result::NotFound,
	utils::{
		FutureBoolExt,
		future::{ReadyBoolExt, TryExtExt},
		str_from_bytes,
		stream::{IterStream, ReadyExt},
	},
	warn,
};
use tuwunel_matrix::{event::check_message_content, pdu::PduBuilder};
use tuwunel_service::{
	Services,
	rooms::timeline::{Local, RoomMutexGuard},
	transaction_ids::ClientTxn,
};

use crate::RumaAdmin;

/// The type of a notice that names none.
const MESSAGE: &str = "m.room.message";

struct Notice<'a> {
	/// The local user the notice is for.
	target: &'a UserId,

	/// The notice's event type, [`MESSAGE`] when absent.
	event_type: Option<&'a str>,

	/// The notice's state key, which makes it a state event.
	state_key: Option<&'a str>,

	content: Raw<RoomMessageEventContent>,

	/// When present, the notice event's ID is recorded as the response to this
	/// transaction.
	client_txn: Option<ClientTxn<'a>>,
}

/// Sends a notice through `POST /_synapse/admin/v1/send_server_notice`.
///
/// Sends a server notice into the target user's system room, creating the room
/// on demand, and returns the sent event's ID.
/// Server notices are always enabled because tuwunel has no separate
/// enablement setting.
pub(crate) async fn admin_send_server_notice_route(
	State(services): State<crate::State>,
	body: RumaAdmin<v1::Request>,
) -> Result<Response> {
	let request = body.body;
	let notice = Notice {
		target: &request.user_id,
		event_type: request.event_type.as_deref(),
		state_key: request.state_key.as_deref(),
		content: request.content,
		client_txn: None,
	};

	send_notice(&services, notice)
		.map_ok(Response::new)
		.await
}

/// Sends a notice through `PUT /_synapse/admin/v1/send_server_notice/{txn_id}`.
///
/// Sends a server notice once for each transaction ID and returns the recorded
/// event ID on replay. The transaction ID stays locked from the lookup through
/// the send, so a simultaneous retry waits and is answered from the record.
pub(crate) async fn admin_send_server_notice_txn_route(
	State(services): State<crate::State>,
	body: RumaAdmin<by_txn::Request>,
) -> Result<Response> {
	let sender_user = body
		.sender_user
		.expect("user must be authenticated for this handler");

	let sender_device = body.sender_device.as_deref();
	let request = body.body;
	let txn_lock = services
		.transaction_ids
		.lock(&request.txn_id)
		.await;

	let response = check_existing_txnid(&services, &sender_user, sender_device, &request.txn_id)
		.map(Result::transpose)
		.await
		.map(|response| ready(response).right_future())
		.unwrap_or_else(|| {
			send_notice_txn(&services, &sender_user, sender_device, request).left_future()
		})
		.await;

	drop(txn_lock);

	response
}

/// Sends a new transaction, recording its event ID for subsequent retries in
/// the notice event's own write.
///
/// The caller checks administrator authorization and existing transactions first.
async fn send_notice_txn(
	services: &Services,
	sender_user: &UserId,
	sender_device: Option<&DeviceId>,
	TxnRequest {
		txn_id,
		user_id,
		event_type,
		state_key,
		content,
		..
	}: TxnRequest,
) -> Result<Response> {
	let client_txn = ClientTxn::Legacy {
		user_id: sender_user,
		device_id: sender_device,
		txn_id: &txn_id,
	};

	let notice = Notice {
		target: &user_id,
		event_type: event_type.as_deref(),
		state_key: state_key.as_deref(),
		content,
		client_txn: Some(client_txn),
	};

	send_notice(services, notice)
		.map_ok(Response::new)
		.await
}

/// Sends an event from the server identity into the target's notice room.
///
/// Reuses prior rooms and invites recipients who are neither joined nor invited.
/// The recipient's lock is held from the search to the end, since a new room is
/// found only once they are invited to it. A missing `m.server_notice` tag is
/// put back, and one that cannot be written does not hold back the notice.
/// Membership and notice events are appended under the same room lock, and the
/// notice event alone answers the request's client transaction, if any.
async fn send_notice(
	services: &Services,
	Notice {
		target,
		event_type,
		state_key,
		content,
		client_txn,
	}: Notice<'_>,
) -> Result<OwnedEventId> {
	if !services.globals.user_is_local(target) {
		return Err!(Request(InvalidParam("Server notices can only be sent to local users")));
	}

	if !services.users.exists(target).await {
		return Err!(Request(NotFound("User not found")));
	}

	let holds_message = event_type.is_none_or(|kind| kind == MESSAGE);
	let is_message = holds_message && state_key.is_none();

	if holds_message {
		check_message_content(content.json())?;
	}

	let notice_lock = services.admin.lock_notices(target).await;
	let room_id = match find_notice_room(services, target).await {
		| Some(room_id) => room_id,
		| None =>
			create_notice_room(services, target)
				.boxed() // cold arm
				.await?,
	};

	services
		.account_data
		.set_room_tag(target, &room_id, TagName::ServerNotice, None)
		.inspect_err(|error| warn!(%room_id, %error, "Failed to tag a server notice room."))
		.await
		.ok();

	let server_user = services.globals.server_user.as_ref();
	let state_lock = services.state.mutex.lock(&room_id).await;

	let is_joined = services.state_cache.is_joined(target, &room_id);
	let is_invited = services.state_cache.is_invited(target, &room_id);
	let needs_invite = is_joined.is_false().and(is_invited.is_false());

	if needs_invite.await {
		let pdu = PduBuilder::state(
			target.as_str(),
			&RoomMemberEventContent::new(MembershipState::Invite),
		);

		services
			.timeline
			.build_and_append_pdu(pdu, server_user, &room_id, &state_lock)
			.boxed() // Cold invitation layout cut.
			.await?;
	}

	let content = Raw::from_raw_value(content.json());

	let pdu = PduBuilder {
		event_type: event_type.unwrap_or(MESSAGE).into(),
		content,
		state_key: state_key.map(Into::into),
		..Default::default()
	};

	let local = Local {
		sender: server_user,
		room_id: &room_id,
		client_txn,
		state_lock: &state_lock,
		ask_antispam: false,
	};

	let event_id = services
		.timeline
		.build_and_append_pdu_with(pdu, local)
		.await?;

	if is_message {
		pin(services, &room_id, event_id.clone(), &state_lock)
			.inspect_err(|error| warn!(%room_id, %error, "Failed to pin a server notice."))
			.await
			.ok();
	}

	drop(state_lock);
	drop(notice_lock);

	Ok(event_id)
}

/// Makes a notice the room's one pinned event.
///
/// Clients take the pinned events of a notice room for its active notices, so
/// the latest notice replaces the one before it.
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		%room_id,
		%event_id,
	),
)]
async fn pin(
	services: &Services,
	room_id: &RoomId,
	event_id: OwnedEventId,
	state_lock: &RoomMutexGuard,
) -> Result<OwnedEventId> {
	let pinned = RoomPinnedEventsEventContent::new(vec![event_id]);
	let server_user = services.globals.server_user.as_ref();

	services
		.timeline
		.build_and_append_pdu(PduBuilder::state("", &pinned), server_user, room_id, state_lock)
		.await
}

/// Finds the first marked room in joined, invited, then left membership order.
///
/// Owns each cursor item before awaiting marker reads and stops at the first
/// match without collecting candidate rooms.
#[tracing::instrument(level = "trace", skip_all)]
async fn find_notice_room(services: &Services, target: &UserId) -> Option<OwnedRoomId> {
	let server_user = services.globals.server_user.as_ref();
	let admin_room = services
		.admin
		.get_admin_room()
		.map(Result::ok)
		.await;

	services
		.state_cache
		.get_shared_rooms(server_user, target)
		.map(ToOwned::to_owned)
		.chain(
			services
				.state_cache
				.rooms_invited(target)
				.map(ToOwned::to_owned),
		)
		.chain(
			services
				.state_cache
				.rooms_left(target)
				.map(ToOwned::to_owned),
		)
		.ready_filter(|room_id| admin_room.as_ref() != Some(room_id))
		.filter_map(async |room_id| {
			room_is_notice(services, target, &room_id)
				.inspect_err(
					|error| warn!(%room_id, %error, "Unreadable notice marker, skipping room"),
				)
				.unwrap_or(false)
				.await
				.then_some(room_id)
		})
		.take(1)
		.ready_fold(None, |_, room_id| Some(room_id))
		.await
}

/// Creates a private room whose recipient can read notices but cannot post.
///
/// The creation event names the recipient, which marks the room as theirs.
/// Initial state is appended in authorization order. The tag and the invitation
/// are left to the caller after the room lock is released.
#[tracing::instrument(level = "debug", skip_all)]
async fn create_notice_room(services: &Services, target: &UserId) -> Result<OwnedRoomId> {
	let room_id = RoomId::new_v1(services.globals.server_name());

	let _short_id = services
		.short
		.get_or_create_shortroomid(&room_id)
		.await?;

	let state_lock = services.state.mutex.lock(&room_id).await;
	let server_user: &UserId = services.globals.server_user.as_ref();

	[
		notice_create_event(target)?,
		PduBuilder::state(
			server_user.as_str(),
			&RoomMemberEventContent::new(MembershipState::Join),
		),
		PduBuilder::state(String::new(), &notice_power_levels(server_user)),
		PduBuilder::state(String::new(), &RoomJoinRulesEventContent::new(JoinRule::Invite)),
		PduBuilder::state(
			String::new(),
			&RoomHistoryVisibilityEventContent::new(HistoryVisibility::Shared),
		),
		PduBuilder::state(String::new(), &RoomGuestAccessEventContent::new(GuestAccess::CanJoin)),
		PduBuilder::state(String::new(), &RoomNameEventContent::new("Server Notices".to_owned())),
	]
	.into_iter()
	.try_stream()
	.try_for_each(|pdu| {
		services
			.timeline
			.build_and_append_pdu(pdu, server_user, &room_id, &state_lock)
			.map_ok(|_| ())
	})
	.await?;

	drop(state_lock);

	Ok(room_id)
}

/// Reserves posting and room administration for the server identity.
///
/// Recipients retain the ability to join and subsequently leave the room.
fn notice_power_levels(server_user: &UserId) -> RoomPowerLevelsEventContent {
	RoomPowerLevelsEventContent {
		users: [(server_user.into(), 100.into())].into(),
		users_default: (-10).into(),
		..Default::default()
	}
}

/// Replays a stored notice response for the requesting user and device.
///
/// Only a missing record is a fresh transaction: a failed read is an error, so
/// a retry never sends a notice its transaction already recorded. Empty
/// transaction data belongs to an incompatible endpoint; invalid event IDs
/// indicate corrupt stored data rather than a fresh transaction.
async fn check_existing_txnid(
	services: &Services,
	sender_user: &UserId,
	sender_device: Option<&DeviceId>,
	txn_id: &TransactionId,
) -> Result<Option<Response>> {
	services
		.transaction_ids
		.existing_txnid(sender_user, sender_device, txn_id)
		.map_ok(|response| notice_response(&response))
		.map(|read| read.present()?.transpose())
		.await
}

/// Decodes a cached event ID while distinguishing incompatible transaction data.
///
/// Empty values identify to-device transactions; malformed IDs are database errors.
fn notice_response(response: &[u8]) -> Result<Response> {
	if response.is_empty() {
		return Err!(Request(InvalidParam(
			"Tried to use txn_id already used for an incompatible endpoint."
		)));
	}

	let event_id = str_from_bytes(response)
		.ok()
		.and_then(|event_id| event_id.try_into().ok())
		.ok_or_else(|| err!(Database("Invalid event_id in txn_id data: {response:?}.")))?;

	Ok(Response::new(event_id))
}

#[cfg(test)]
mod tests {
	use ruma::{Int, user_id};

	use super::notice_power_levels;

	#[test]
	fn power_levels_mute_the_target() {
		let server = user_id!("@server:example.com");
		let power_levels = notice_power_levels(server);

		assert_eq!(power_levels.users.get(server), Some(&Int::from(100)));
		assert_eq!(power_levels.users_default, Int::from(-10));
		assert_eq!(power_levels.events_default, Int::from(0));
		assert!(power_levels.users_default < power_levels.events_default);
	}
}
