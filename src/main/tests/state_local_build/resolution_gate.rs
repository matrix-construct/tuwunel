use std::collections::BTreeSet;

use futures::StreamExt;
use tuwunel_core::{
	Error, Result, async_noinline, err,
	ruma::{
		EventId, MilliSecondsSinceUnixEpoch, OwnedEventId, RoomId, UserId,
		events::{StateEventType, room::topic::RoomTopicEventContent},
		uint,
	},
};
use tuwunel_matrix::pdu::PduBuilder;
use tuwunel_service::Services;

use super::helpers::{
	SignedPdu, append_state, assert_accepts, create_room, set_forward_extremity, sign_message,
};
use crate::sign::sign;

/// An accepted topic that is the room's sole forward extremity, on the room's
/// own state, becomes current though its `origin_server_ts` is earlier than
/// that of the topic it replaces.
///
/// Beside a surviving branch, or on a state the room has moved past, it is
/// resolved against the room's state and the replaced topic keeps the cell.
// size firewall
#[async_noinline]
pub(super) async fn in_order_state<'a>(
	services: &'a Services,
	base: &'a str,
	token: &'a str,
	user_id: &'a UserId,
) -> Result {
	let step =
		|label: &'static str| move |error: Error| err!("in-order state {label} failed: {error}");

	let label = "sole extremity";
	let sole_room = create_room(services, base, token)
		.await
		.map_err(step(label))?;

	sole_extremity_keeps_its_cell(services, user_id, &sole_room)
		.await
		.map_err(step(label))?;

	let label = "surviving branch";
	let survivor_room = create_room(services, base, token)
		.await
		.map_err(step(label))?;

	surviving_branch_resolves(services, user_id, &survivor_room)
		.await
		.map_err(step(label))?;

	let label = "moved state";
	let moved_room = create_room(services, base, token)
		.await
		.map_err(step(label))?;

	moved_state_resolves(services, user_id, &moved_room)
		.await
		.map_err(step(label))
}

async fn sole_extremity_keeps_its_cell(
	services: &Services,
	user_id: &UserId,
	room_id: &RoomId,
) -> Result {
	let replaced = deliver_topic(services, user_id, room_id, "replaced").await?;
	let (incoming, incoming_json) = sign_after(services, user_id, room_id, &replaced).await?;

	assert_accepts(services, room_id, &incoming, incoming_json, "earlier topic").await?;
	assert_extremities(
		services,
		room_id,
		&[&incoming.event_id],
		"the earlier topic did not become the sole forward extremity",
	)
	.await;

	assert_holder(
		services,
		room_id,
		&StateEventType::RoomTopic,
		&incoming.event_id,
		"the sole extremity lost its cell to the topic it replaced",
	)
	.await
}

async fn surviving_branch_resolves(
	services: &Services,
	user_id: &UserId,
	room_id: &RoomId,
) -> Result {
	let replaced = deliver_topic(services, user_id, room_id, "replaced").await?;
	let (survivor, survivor_json) = sign_message(services, user_id, room_id, "survivor").await?;

	assert_accepts(services, room_id, &survivor, survivor_json, "surviving message").await?;

	let (incoming, incoming_json) = sign_after(services, user_id, room_id, &replaced).await?;

	set_forward_extremity(services, room_id, &survivor.event_id).await;
	assert_accepts(services, room_id, &incoming, incoming_json, "concurrent earlier topic")
		.await?;

	assert_extremities(
		services,
		room_id,
		&[&survivor.event_id, &incoming.event_id],
		"the surviving branch did not stay a forward extremity",
	)
	.await;

	assert_holder(
		services,
		room_id,
		&StateEventType::RoomTopic,
		&replaced,
		"a surviving branch kept the earlier topic from resolution",
	)
	.await
}

async fn moved_state_resolves(services: &Services, user_id: &UserId, room_id: &RoomId) -> Result {
	let replaced = deliver_topic(services, user_id, room_id, "replaced").await?;
	let renamed = append_state(services, user_id, room_id, "renamed").await?;

	// The rename stays current but drops out of the forward extremities.
	let (incoming, incoming_json) = sign_after(services, user_id, room_id, &replaced).await?;

	assert_accepts(services, room_id, &incoming, incoming_json, "earlier topic on moved state")
		.await?;

	assert_extremities(
		services,
		room_id,
		&[&incoming.event_id],
		"the earlier topic did not become the sole forward extremity",
	)
	.await;

	assert_holder(
		services,
		room_id,
		&StateEventType::RoomTopic,
		&replaced,
		"an event on a state the room moved past skipped resolution",
	)
	.await?;

	assert_holder(
		services,
		room_id,
		&StateEventType::RoomName,
		&renamed,
		"the room's own state change was lost",
	)
	.await
}

async fn deliver_topic(
	services: &Services,
	user_id: &UserId,
	room_id: &RoomId,
	topic: &str,
) -> Result<OwnedEventId> {
	let builder = PduBuilder::state("", &RoomTopicEventContent::new(topic.to_owned()));
	let (pdu, pdu_json) = sign(services, user_id, room_id, builder).await?;

	assert_accepts(services, room_id, &pdu, pdu_json, topic).await?;

	Ok(pdu.event_id)
}

/// Signs a topic citing only `prev`, with an `origin_server_ts` below that of
/// every topic delivered at the current time.
///
/// It leaves `prev` as the room's sole forward extremity, so a case wanting
/// another branch beside the topic restores that branch before delivery.
async fn sign_after(
	services: &Services,
	user_id: &UserId,
	room_id: &RoomId,
	prev: &EventId,
) -> Result<SignedPdu> {
	let builder = PduBuilder {
		timestamp: Some(MilliSecondsSinceUnixEpoch(uint!(1))),
		..PduBuilder::state("", &RoomTopicEventContent::new("incoming".to_owned()))
	};

	set_forward_extremity(services, room_id, prev).await;

	sign(services, user_id, room_id, builder).await
}

async fn assert_extremities(
	services: &Services,
	room_id: &RoomId,
	expected: &[&OwnedEventId],
	context: &str,
) {
	let extremities: BTreeSet<_> = services
		.state
		.get_forward_extremities(room_id)
		.map(ToOwned::to_owned)
		.collect()
		.await;

	let expected: BTreeSet<_> = expected.iter().copied().cloned().collect();

	assert_eq!(extremities, expected, "{context}");
}

async fn assert_holder(
	services: &Services,
	room_id: &RoomId,
	event_type: &StateEventType,
	expected: &EventId,
	context: &str,
) -> Result {
	let holder = services
		.state_accessor
		.room_state_get_id(room_id, event_type, "")
		.await?;

	assert_eq!(holder.as_str(), expected.as_str(), "{context}");

	Ok(())
}
