use tuwunel_core::{
	Result,
	ruma::{EventId, UserId, events::room::message::RoomMessageEventContent},
};
use tuwunel_matrix::pdu::PduBuilder;
use tuwunel_service::Services;

use super::{
	helpers::{
		ExpectedWalkOutcome, append_message, append_state, assert_fetches, create_room,
		sign_message, sign_outlier_message,
	},
	states::{dangle_state, deliver_sibling, state_before},
};

pub(super) async fn degree_one_state_miss(
	services: &Services,
	base: &str,
	token: &str,
	user_id: &UserId,
) -> Result {
	let room_id = create_room(services, base, token).await?;
	let boundary = append_message(services, user_id, &room_id, "degree one boundary").await?;
	let (incoming, incoming_json) =
		sign_outlier_message(services, user_id, &room_id, "degree one top").await?;

	dangle_state(services, &room_id, &boundary).await?;
	assert_all_committed(services, incoming.event_id.as_ref(), "degree one state miss").await?;
	assert_fetches(
		services,
		&room_id,
		&incoming,
		incoming_json,
		ExpectedWalkOutcome::AllCommitted,
		"degree one state miss",
	)
	.await
}

pub(super) async fn sibling_state_miss(
	services: &Services,
	base: &str,
	token: &str,
	user_id: &UserId,
) -> Result {
	let room_id = create_room(services, base, token).await?;
	let boundary = append_message(services, user_id, &room_id, "sibling boundary").await?;

	append_state(services, user_id, &room_id, "sibling left change").await?;

	let left = append_message(services, user_id, &room_id, "sibling left").await?;
	let right = PduBuilder::timeline(&RoomMessageEventContent::text_plain("sibling right"));
	let right = deliver_sibling(services, right, user_id, &room_id, &boundary).await?;

	let (incoming, incoming_json) =
		sign_message(services, user_id, &room_id, "sibling top").await?;

	let left_state = state_before(services, &left).await?;
	let right_state = state_before(services, &right).await?;

	assert_eq!(incoming.prev_events.len(), 2, "sibling fixture did not fork");
	assert_ne!(left_state, right_state, "sibling fixture states did not diverge");

	services
		.timeline
		.add_pdu_outlier(&incoming.event_id, &incoming_json);

	dangle_state(services, &room_id, &left).await?;
	assert_all_committed(services, incoming.event_id.as_ref(), "sibling state miss").await?;
	assert_fetches(
		services,
		&room_id,
		&incoming,
		incoming_json,
		ExpectedWalkOutcome::AllCommitted,
		"sibling state miss",
	)
	.await
}

async fn assert_all_committed(services: &Services, event_id: &EventId, context: &str) -> Result {
	let report = services
		.event_handler
		.local_state_report(event_id)
		.await?;

	assert_eq!(report.visited, 0, "{context} unexpectedly walked a held event");
	assert_eq!(report.gate_drops, 0, "{context} became a denial");
	assert_eq!(
		report.fallback.as_deref(),
		Some("all_committed"),
		"{context} used the wrong fallback",
	);

	assert_eq!(report.state_len, None, "{context} produced state");

	Ok(())
}
