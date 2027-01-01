//! A local send stages a federation record.
//!
//! An append stages it in the event's own write. When another path placed the
//! event first, the send stages it with the answer to its transaction.

use ruma::{device_id, event_id, room_id};
use tuwunel_core::{Result, config::Figment};

use super::{batched, key, placed};
use crate::{
	rooms::obligations::{
		Audience,
		key::{audience, encode, tag},
	},
	test_utils::{fixture, pdu_id, public_room, state_pointer, timeline_room},
	transaction_ids::{ClientTxn, RoomScope, RoomTxn},
};

#[tokio::test]
#[tracing::instrument(level = "debug")]
async fn a_local_append_stages_its_federation_record_in_the_events_write() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (local, ingress) = (pdu_id(10), pdu_id(11));
	let (pdu, json) = batched(event_id!("$handed:localhost"))?;
	let local_keys = placed(services, (&pdu, &json), local, Some(Audience::RoomAndTarget));
	let ingress_keys = placed(services, (&pdu, &json), ingress, None);
	let record = encode(&local, tag::FEDERATION);
	let unstaged = key("roomeffectpdu_obligation", &encode(&ingress, tag::FEDERATION));
	let value = services.db["roomeffectpdu_obligation"]
		.get(&record)
		.await?;

	assert!(local_keys.contains(&key("pduid_pdu", local.as_bytes())), "the event's row");
	assert!(
		local_keys.contains(&key("roomeffectpdu_obligation", &record)),
		"and its federation record"
	);

	assert_eq!(audience(&value), (Audience::RoomAndTarget, None), "naming the audience");
	assert!(!ingress_keys.contains(&unstaged), "an event a peer sent stages none");

	Ok(())
}

#[tokio::test]
#[tracing::instrument(level = "debug")]
async fn a_relayed_copy_commits_its_answer_and_record_in_one_late_write() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let id = pdu_id(12);
	let (pdu, json) = batched(event_id!("$relayed:localhost"))?;
	let room_txn = RoomTxn {
		user_id: &pdu.sender,
		device_id: Some(device_id!("DEVICE")),
		txn_id: "relayed".into(),
		room_id: &pdu.room_id,
	};

	let scope = RoomScope::Send("m.room.message");

	placed(services, (&pdu, &json), id, None);

	let answered = services
		.timeline
		.already_placed(&pdu, &id, Some(ClientTxn::Room(room_txn, scope)))
		.await?;

	let record = services.db["roomeffectpdu_obligation"]
		.get(&encode(&id, tag::FEDERATION))
		.await?;

	let response = services
		.transaction_ids
		.existing_room_txnid(room_txn, scope)
		.await?;

	assert_eq!(answered, pdu.event_id, "the copy answers the send");
	assert_eq!(
		audience(&record),
		(Audience::RoomAndTarget, None),
		"its record names the audience, and no state in a room without one"
	);

	assert_eq!(&*response, pdu.event_id.as_bytes(), "the transaction records the copy");
	assert_eq!(services.obligations.unwritten_hints(), 0, "hinted once both committed");

	Ok(())
}

#[tokio::test]
#[tracing::instrument(level = "debug")]
async fn a_relayed_local_send_names_the_rooms_state() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!relayed:localhost");
	let events = public_room(services, room)?;
	let [.., (event_id, _)] = events.clone();

	timeline_room(services, room, events).await?;

	let pdu = services.timeline.get_pdu(&event_id).await?;
	let id = services.timeline.get_pdu_id(&event_id).await?;
	let pointer = state_pointer(services, room);
	let record = async || {
		services.db["roomeffectpdu_obligation"]
			.get(&encode(&id, tag::FEDERATION))
			.await
			.ok()
			.map(|value| audience(&value))
	};

	let _state_lock = services.state.mutex.lock(room).await;
	let pointers = &services.db["roomid_shortstatehash"];

	pointers.insert(room, b"bad");

	let refused = services
		.timeline
		.already_placed(&pdu, &id, None)
		.await;

	assert!(refused.is_err(), "an unreadable pointer refuses the send");
	assert_eq!(record().await, None, "with no record staged");

	pointers.insert(room, pointer.expect("the room has state").to_be_bytes());
	services
		.timeline
		.already_placed(&pdu, &id, None)
		.await?;

	assert_eq!(
		record().await,
		Some((Audience::RoomAndTarget, pointer)),
		"its record names the room's state under the send's guard"
	);

	Ok(())
}
