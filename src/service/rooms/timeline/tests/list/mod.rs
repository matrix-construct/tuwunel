use ruma::{
	events::room::{
		member::MembershipState, name::RoomNameEventContent, topic::RoomTopicEventContent,
	},
	room_id, user_id,
};
use tuwunel_core::{Result, config::Figment, utils::result::NotFound};
use tuwunel_matrix::pdu::PduBuilder;

use crate::test_utils::{fixture, invite_only, membership};

/// A list of events ends at the first one refused, and keeps those before it.
///
/// The refused event is a join sent for another user, between a name that stays
/// and a topic that is never sent.
#[tokio::test]
#[tracing::instrument(level = "debug")]
async fn a_refused_event_ends_its_list() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, creator) = (room_id!("!list:localhost"), user_id!("@creator:localhost"));
	let state_lock = services.state.mutex.lock(room).await;

	invite_only(services, room, creator, &state_lock).await?;

	let events = [
		PduBuilder::state("", &RoomNameEventContent::new("kept".to_owned())),
		membership(user_id!("@other:localhost"), MembershipState::Join),
		PduBuilder::state("", &RoomTopicEventContent::new("never sent".to_owned())),
	];

	let listed = services
		.timeline
		.build_and_append_pdus(events, creator, room, &state_lock)
		.await;

	let accessor = &services.state_accessor;

	assert!(listed.is_err());
	assert_eq!(accessor.get_name(room).await?, "kept");
	assert!(accessor.get_room_topic(room).await.is_not_found());

	Ok(())
}
