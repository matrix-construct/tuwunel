#![cfg(test)]

use serde_json::json;
use tuwunel_core::{
	Err, Result,
	ruma::{OwnedRoomId, UserId, events::room::message::RoomMessageEventContent},
};
use tuwunel_matrix::pdu::PduBuilder;
use tuwunel_service::{
	Services,
	users::{NewDevice, Register},
};

use self::{client::Client, fixture::boot};

#[expect(dead_code)] // Only room creation and the readiness probe are used from the harness.
mod client;
mod fixture;

#[test]
fn discarded_build_allocates_no_short_id() -> Result {
	boot("short-event-id-allocation", [], exercise)
}

async fn exercise(services: &Services, base: &str) -> Result {
	let user_id = UserId::parse_with_server_name("shortid", services.globals.server_name())?;
	let token = "short-event-id-allocation-token-00000000";

	services
		.users
		.full_register(Register {
			user_id: Some(&user_id),
			password: Some("short-event-id-allocation-password"),
			..Default::default()
		})
		.await?;

	let new_device = NewDevice {
		access_token: Some(token),
		..Default::default()
	};

	services
		.users
		.create_device(&user_id, new_device)
		.await?;

	let room_id = create_room(services, base, token).await?;
	let state_lock = services.state.mutex.lock(&room_id).await;
	let discarded = PduBuilder::timeline(&RoomMessageEventContent::text_plain("discarded"));

	let (pdu, _) = services
		.timeline
		.create_hash_and_sign_event(discarded, &user_id, &room_id, &state_lock)
		.await?;

	if services
		.short
		.get_shorteventid(&pdu.event_id)
		.await
		.is_ok()
	{
		return Err!("discarded build allocated a short event id");
	}

	let persisted = PduBuilder::timeline(&RoomMessageEventContent::text_plain("persisted"));
	let event_id = services
		.timeline
		.build_and_append_pdu(persisted, &user_id, &room_id, &state_lock)
		.await?;

	if services
		.short
		.get_shorteventid(&event_id)
		.await
		.is_err()
	{
		return Err!("persisted build did not allocate a short event id");
	}

	Ok(())
}

async fn create_room(services: &Services, base: &str, token: &str) -> Result<OwnedRoomId> {
	Client { services, base, token }
		.create_room(&json!({}))
		.await
}
