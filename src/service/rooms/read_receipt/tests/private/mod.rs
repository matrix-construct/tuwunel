use ruma::{
	EventId, MilliSecondsSinceUnixEpoch, RoomId,
	api::appservice::{Namespaces, Registration},
	events::receipt::ReceiptThread,
	uint,
};
use serde_json::{Value as JsonValue, from_slice, json};
use tuwunel_core::{Error, Result, config::Figment};
use tuwunel_matrix::pdu::PduCount;

use super::{PrivateRead, marker as base_marker};
use crate::{
	Services,
	sending::{Destination, SendingEvent},
	test_utils::{
		alice, appservice_registration, loaded_fixture, namespace, room, timeline_room,
	},
};

const ROOM: &str = "!receipts:localhost";
const ROOT: &str = "$root";

/// A private receipt goes to its reader's bridge alone.
///
/// The bridge has the reader in its namespace, follows the room and asked for
/// ephemeral events. One that follows the room without a claim on the reader
/// gets nothing, and neither does one that lacks any other of the three or an
/// address.
#[tokio::test]
async fn private_receipts_reach_only_their_users_bridge() -> Result {
	let Some(fixture) = loaded_fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let events = timeline(services).await?;
	let (alice, rooms) = (alice().as_str(), ROOM);
	let bridges = [
		bridge("reader", alice, rooms),
		bridge("follower", "@other:localhost", rooms),
		bridge("elsewhere", alice, "!other:localhost"),
		Registration {
			receive_ephemeral: false,
			..bridge("no_ephemeral", alice, rooms)
		},
		Registration {
			url: None,
			..bridge("addressless", alice, rooms)
		},
	];

	for registration in bridges {
		services
			.appservice
			.register_appservice(registration)
			.await?;
	}

	sent(services);

	let thread = ReceiptThread::Thread(ROOT.try_into()?);
	let threaded = json!({ "ts": 7, "thread_id": ROOT });
	let reads = [
		(ReceiptThread::Unthreaded, &events[0], json!({ "ts": 7 })),
		(thread, &events[1], threaded),
	];

	for (thread, (event_id, count), receipt) in reads {
		let marker = PrivateRead {
			count: *count,
			ts: MilliSecondsSinceUnixEpoch(uint!(7)),
			..marker(&thread)
		};

		assert!(
			services
				.read_receipt
				.private_read_set(marker)
				.await
		);

		let expected = json!({
			"type": "m.receipt",
			"room_id": ROOM,
			"content": { event_id: { "m.read.private": { alice: receipt } } },
		});

		assert_eq!(sent(services), [("reader".to_owned(), expected)]);
	}

	Ok(())
}

/// A private receipt is sent once, when it advances.
///
/// The same position again and an earlier one send nothing, and neither does a
/// marker the server sets on the user's behalf.
#[tokio::test]
async fn a_private_receipt_is_sent_once() -> Result {
	let Some(fixture) = loaded_fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let events = timeline(services).await?;

	services
		.appservice
		.register_appservice(bridge("reader", alice().as_str(), ROOM))
		.await?;

	sent(services);

	let [(_, earlier), (_, later)] = &events;
	let read = |count: &u64| PrivateRead {
		count: *count,
		..marker(&ReceiptThread::Main)
	};

	let own = PrivateRead { announce: false, ..read(earlier) };
	let steps = [
		("unannounced", own, true, 0),
		("first", read(later), true, 1),
		("again", read(later), false, 0),
		("earlier", read(earlier), false, 0),
	];

	for (step, marker, advances, copies) in steps {
		let advanced = services
			.read_receipt
			.private_read_set(marker)
			.await;

		assert_eq!(advanced, advances, "{step}");
		assert_eq!(sent(services).len(), copies, "{step}");
	}

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn timeline(services: &Services) -> Result<[(String, u64); 2]> {
	let room_id = <&RoomId>::try_from(ROOM)?;
	let events = room(services, room_id)?;
	let [create, join] = events.clone().map(|(event_id, _)| event_id);

	timeline_room(services, room_id, events).await?;

	let position = async |event_id: &EventId| {
		let count = services.timeline.get_pdu_count(event_id).await?;
		let PduCount::Normal(count) = count else {
			panic!("{event_id} is backfilled");
		};

		Ok::<_, Error>((event_id.to_string(), count))
	};

	Ok([position(&create).await?, position(&join).await?])
}

/// A registration that claims these users and rooms and takes ephemeral events.
///
/// Each pattern of its namespaces is the plain ID.
fn bridge(id: &str, users: &str, rooms: &str) -> Registration {
	let namespaces = Namespaces {
		users: namespace(users),
		rooms: namespace(rooms),
		..Namespaces::new()
	};

	let registration = appservice_registration(id, namespaces);

	Registration { receive_ephemeral: true, ..registration }
}

/// Takes what was sent to appservices since the last call.
///
/// Each event comes with the registration ID it was sent to.
fn sent(services: &Services) -> Vec<(String, JsonValue)> {
	services
		.sending
		.take_dispatched()
		.filter_map(|(dest, event)| match (dest, event) {
			| (Destination::Appservice(id), SendingEvent::Edu(edu)) => Some((id, edu)),
			| _ => None,
		})
		.map(|(id, edu)| (id, from_slice(&edu).expect("the event is JSON")))
		.collect()
}

fn marker(thread: &ReceiptThread) -> PrivateRead<'_> {
	let room = ROOM.try_into().expect("a room ID");

	PrivateRead {
		announce: true,
		thread,
		..base_marker(alice(), room)
	}
}
