//! Every state a room's rows name is stored, and every state stored beside the
//! room's own is named.
//!
//! The states a room has are read from the meta map, not from the rows that name
//! them, so one that no row names is found.

use std::{collections::BTreeSet, iter::once};

use futures::TryStreamExt;
use tuwunel_core::{
	Result, boxed,
	result::NotFound,
	ruma::{
		EventId, RoomId, UserId,
		events::room::{message::RoomMessageEventContent, topic::RoomTopicEventContent},
	},
	utils::stream::TryReadyExt,
};
use tuwunel_matrix::pdu::PduBuilder;
use tuwunel_service::{
	Services,
	rooms::{
		manifold::meta::{Key, Kind, Meta},
		short::ShortStateHash,
		state::event_row::State as EventState,
	},
};

use super::{
	helpers::{append_message, append_state, create_room, forward_extremities},
	states::deliver_sibling,
};

/// Every state a room's pointer and its events' rows name is a version of the
/// room, and its one side version is the one they name.
///
/// A topic is delivered beside the room's newer name, so its row records no state
/// after it. A message delivered over the topic alone then has that state before
/// it, a side version the topic's row takes up.
// size firewall
#[boxed]
pub(super) async fn every_handle_of_a_fresh_room_has_a_meta_row<'a>(
	services: &'a Services,
	base: &'a str,
	token: &'a str,
	user_id: &'a UserId,
) -> Result {
	let room_id = &*create_room(services, base, token).await?;
	let leaves = forward_extremities(services, room_id).await;
	let [opening] = &*leaves else {
		panic!("a fresh room has one forward extremity: {leaves:?}");
	};

	append_state(services, user_id, room_id, "newer name").await?;
	append_message(services, user_id, room_id, "newer message").await?;

	let topic = PduBuilder::state("", &RoomTopicEventContent::new("beside".to_owned()));
	let topic = deliver_sibling(services, topic, user_id, room_id, opening).await?;
	let alone = event_state(services, &topic).await?;

	assert_eq!(alone.map(|row| row.after), Some(None), "the topic records a state after it");

	let message = PduBuilder::timeline(&RoomMessageEventContent::text_plain("over the topic"));
	let message = deliver_sibling(services, message, user_id, room_id, &topic).await?;
	let followed = event_state(services, &topic)
		.await?
		.and_then(|row| row.after);

	let before = event_state(services, &message)
		.await?
		.map(|row| row.before);

	assert!(followed.is_some(), "the topic's row takes up no state after it");
	assert_eq!(before, followed, "the message has another state before it");

	for handle in named_states(services, room_id).await? {
		let version = services.manifold.resolve(handle).await?;

		assert!(
			version.is_some_and(|version| version.room_id == room_id),
			"{handle} is no version of {room_id}"
		);
	}

	let side = side_versions(services, room_id).await?;

	assert_eq!(side, Vec::from_iter(followed), "a side version no row names");

	Ok(())
}

/// The states named by a room's pointer and by the rows of its timeline's events.
///
/// The create event has no row, since no state is before it.
async fn named_states(services: &Services, room_id: &RoomId) -> Result<BTreeSet<ShortStateHash>> {
	let pointer = services
		.state
		.get_room_shortstatehash(room_id)
		.await?;

	let recorded: Vec<_> = services
		.timeline
		.pdus(None, room_id, None)
		.and_then(async |(_, pdu)| event_state(services, &pdu.event_id).await)
		.try_collect()
		.await?;

	let unrecorded = recorded
		.iter()
		.filter(|row| row.is_none())
		.count();

	assert_eq!(unrecorded, 1, "an event besides the create has no row");

	let states = recorded
		.into_iter()
		.flatten()
		.flat_map(|EventState { before, after }| once(before).chain(after))
		.chain(once(pointer))
		.collect();

	Ok(states)
}

async fn event_state(services: &Services, event_id: &EventId) -> Result<Option<EventState>> {
	let shorteventid = services.short.get_shorteventid(event_id).await?;

	services
		.state
		.get_event_state(shorteventid)
		.await
		.present()
}

async fn side_versions(services: &Services, room_id: &RoomId) -> Result<Vec<ShortStateHash>> {
	services
		.db
		.get("shortstatehash_statemeta")?
		.raw_stream()
		.ready_try_filter_map(|(key, value)| {
			let Key::Version(handle) = Key::decode(key)? else {
				return Ok(None);
			};

			let meta = Meta::decode(value)?;
			let is_side = meta.room_id == room_id && matches!(meta.kind, Kind::Side { .. });

			Ok(is_side.then_some(handle))
		})
		.try_collect()
		.await
}
