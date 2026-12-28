use ruma::{RoomVersionId, event_id, user_id};
use serde_json::value::to_raw_value;
use tuwunel_core::{Result, config::Figment};

use super::Eval;
use crate::test_utils::{Followed, fixture, followed_room};

/// A version 12 create event is taken from an answer with missing events.
///
/// It names no room, so the room asked about stands in for it.
#[tokio::test]
async fn a_missing_v12_create_event_is_landed() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let creator = user_id!("@bob:remote.example");
	let Followed { room, create: (create_id, create), .. } =
		followed_room(services, creator).await?;

	let eval = Eval {
		origin: creator.server_name(),
		room_id: &room,
		event_id: event_id!("$incoming"),
		room_version: &RoomVersionId::V12,
		create_event_id: &create_id,
		recursion_level: 0,
		auth_events_known: false,
	};

	services
		.event_handler
		.land_missing_event(eval, &to_raw_value(&create)?)
		.await
}
