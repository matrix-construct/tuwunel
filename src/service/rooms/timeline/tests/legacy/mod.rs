//! Checks that events built in room versions 1 and 2 verify as they are sent.

use ruma::{
	RoomVersionId,
	events::room::{create::RoomCreateEventContent, member::MembershipState},
	room_id,
	signatures::Verified,
};
use serde_json::json;
use tuwunel_core::{Result, config::Figment};
use tuwunel_matrix::pdu::{PduBuilder, into_outgoing_federation};

use crate::test_utils::{alice, fixture, membership, send};

/// An event sent to a room version 1 or 2 room verifies in its federation form.
///
/// Its signature covers the hashes in its references, so a reference signed in
/// any other form than it is sent in makes other servers drop the event.
#[tokio::test]
async fn an_event_in_a_legacy_room_verifies_as_sent() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let rooms = [
		(room_id!("!first:localhost"), RoomVersionId::V1),
		(room_id!("!second:localhost"), RoomVersionId::V2),
	];

	for (room, version) in rooms {
		let state_lock = services.state.mutex.lock(room).await;
		let _short_id = services
			.short
			.get_or_create_shortroomid(room)
			.await?;

		let create = RoomCreateEventContent {
			room_version: version.clone(),
			..RoomCreateEventContent::new_v1(alice().to_owned())
		};

		for builder in
			[PduBuilder::state("", &create), membership(alice(), MembershipState::Join)]
		{
			services
				.timeline
				.build_and_append_pdu(builder, alice(), room, &state_lock)
				.await?;
		}

		let content = json!({ "msgtype": "m.text", "body": "hi" });
		let sent = send(services, room, alice(), content, &state_lock).await?;
		let stored = services.timeline.get_pdu_json(&sent).await?;
		let wire = into_outgoing_federation(stored, &version);
		let verified = services
			.server_keys
			.verify_event_no_fetch(&wire, &version)
			.await?;

		assert_eq!(verified, Verified::All, "{version}");
	}

	Ok(())
}
