use serde_json::{
	Value,
	value::{RawValue as RawJsonValue, to_raw_value},
};
use tuwunel_core::{
	Result,
	itertools::Itertools,
	ruma::{
		EventId, OwnedEventId, OwnedRoomId, RoomId, RoomVersionId, UserId,
		api::{
			OutgoingRequest,
			federation::{
				authentication::ServerSignatures,
				membership::{
					create_join_event::v2::Request as JoinRequest,
					create_leave_event::v2::Request as LeaveRequest,
				},
			},
			path_builder::SinglePath,
		},
		events::{
			StateEventType,
			room::{
				create::RoomCreateEventContent,
				join_rules::{JoinRule, RoomJoinRulesEventContent},
				member::{MembershipState, RoomMemberEventContent},
			},
		},
		room_id,
	},
};
use tuwunel_matrix::pdu::PduBuilder;
use tuwunel_service::Services;

use super::{client::Client, federation::submit, membership_pdu::prepare, room_state::state_id};

/// A version 1 room refuses a join or a leave sent under the ID of another room's
/// event, and a join sent under the ID of another user's join.
///
/// In room version 1 the sender names an event's ID. Answered as a repeat of the
/// held event, the join would be served the other room's state, or an event of
/// the room that the joining server may not see. A join repeated under its own ID
/// is still answered from the one stored.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn a_named_event_binds_to_the_room(
	owner: &Client<'_>,
	owner_id: &UserId,
	member_id: &UserId,
	held: &EventId,
) -> Result {
	let services = owner.services;
	let room = room_id!("!legacy:localhost");

	create_room(services, room, owner_id).await?;

	let join = prepare(services, member_id, room, MembershipState::Join).await?;

	let first = joined(owner, room, &join.event_id, &join.pdu).await?;
	let renamed = changed(&join.pdu, |pdu| pdu["content"]["displayname"] = "Retried".into())?;
	let repeated = joined(owner, room, &join.event_id, &renamed).await?;

	assert_eq!(repeated, first, "the repeated join is not answered from the stored one");

	let owner_join =
		state_id(services, room, &StateEventType::RoomMember, owner_id.as_str()).await?;

	let leave = prepare(services, member_id, room, MembershipState::Leave).await?;

	refused(owner, JoinRequest::new, room, held, &join.pdu).await?;
	refused(owner, JoinRequest::new, room, &owner_join, &join.pdu).await?;
	refused(owner, LeaveRequest::new, room, held, &leave.pdu).await?;

	let still_joined = services
		.state_cache
		.is_joined(member_id, room)
		.await;

	assert!(still_joined, "the refused leave left the room");

	Ok(())
}

/// Creates a public version 1 room.
///
/// No client request can create one, so its first events are appended directly.
/// An append needs the room's short ID, which is made first.
#[tracing::instrument(level = "debug", skip_all)]
async fn create_room(services: &Services, room: &RoomId, creator: &UserId) -> Result {
	services
		.short
		.get_or_create_shortroomid(room)
		.await?;

	let create = RoomCreateEventContent {
		room_version: RoomVersionId::V1,
		..RoomCreateEventContent::new_v1(creator.to_owned())
	};

	let join = RoomMemberEventContent::new(MembershipState::Join);
	let events = [
		PduBuilder::state("", &create),
		PduBuilder::state(creator.as_str(), &join),
		PduBuilder::state("", &RoomJoinRulesEventContent::new(JoinRule::Public)),
	];

	let state_lock = services.state.mutex.lock(room).await;

	services
		.timeline
		.build_and_append_pdus(events, creator, room, &state_lock)
		.await
}

/// Submits a join the route must accept, returning the join and the state it
/// answers.
///
/// The state is sorted, since the route answers it in no fixed order.
#[tracing::instrument(level = "debug", skip_all)]
async fn joined(
	client: &Client<'_>,
	room: &RoomId,
	event_id: &EventId,
	pdu: &RawJsonValue,
) -> Result<(Value, Vec<String>)> {
	let Client { services, base, .. } = *client;
	let (status, body) =
		submit(services, base, JoinRequest::new, room, event_id, pdu.to_owned()).await?;

	assert_eq!(status, 200, "{body}");

	let answer: Value = serde_json::from_str(&body)?;
	let state = answer["state"]
		.as_array()
		.into_iter()
		.flatten()
		.map(ToString::to_string)
		.sorted_unstable()
		.collect();

	Ok((answer["event"].clone(), state))
}

/// Submits an event under another event's ID, which the route must refuse.
///
/// The path names the same ID as the event, as an honest peer's request does.
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		%event_id,
	),
)]
async fn refused<New, T>(
	client: &Client<'_>,
	new: New,
	room: &RoomId,
	event_id: &EventId,
	pdu: &RawJsonValue,
) -> Result
where
	New: FnOnce(OwnedRoomId, OwnedEventId, Box<RawJsonValue>) -> T,
	T: OutgoingRequest<Authentication = ServerSignatures, PathBuilder = SinglePath>,
{
	let pdu = changed(pdu, |pdu| pdu["event_id"] = event_id.as_str().into())?;
	let (status, body) = submit(client.services, client.base, new, room, event_id, pdu).await?;
	let error: Value = serde_json::from_str(&body)?;
	let answered = (status, &error["errcode"]);

	assert_eq!(answered, (400, &"M_INVALID_PARAM".into()), "{event_id}: {body}");

	Ok(())
}

/// Applies a change to an event without renewing its signature.
///
/// Both uses are answered before any signature is checked: one event repeats a
/// stored one, and the other is refused for the ID it has.
fn changed<Change>(pdu: &RawJsonValue, change: Change) -> Result<Box<RawJsonValue>>
where
	Change: FnOnce(&mut Value),
{
	let mut pdu: Value = serde_json::from_str(pdu.get())?; // the change takes &mut

	change(&mut pdu);

	Ok(to_raw_value(&pdu)?)
}
