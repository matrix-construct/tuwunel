use std::iter::once;

use ruma::device_id;
use serde_json::{from_value, json};
use tuwunel_core::{Result, utils::result::NotFound};

use super::{
	Destination, Selection, SendingEvent, SendingFutures, TransactionStatus, TransactionStatuses,
	WakeQueue, enqueue, fixture, pdu_id,
};
use crate::test_utils::{alice, create_devices};

#[tokio::test]
async fn reused_destination_promotes_first_request_after_cleanup() -> Result {
	let Some(fixture) = fixture(false, -1).await? else {
		return Ok(());
	};

	let sending = &fixture.services.sending;
	let active = &sending.db.db["servercurrentevent_data"];
	let queued = &sending.db.db["servernameevent_data"];
	let destinations = [
		Destination::Appservice("cleanup".into()),
		Destination::Push("@u:localhost".try_into()?, "cleanup".into()),
	];

	for dest in destinations {
		let old = enqueue(sending, &dest, SendingEvent::Pdu(pdu_id(1)));
		let mut futures = SendingFutures::new();
		let mut statuses = TransactionStatuses::new();

		sending.db.mark_as_active(once(&old));
		sending
			.startup_netburst(0, &mut futures, &mut statuses, &mut WakeQueue::new())
			.await;

		assert!(futures.is_empty());
		assert!(matches!(statuses.get(&dest), Some(TransactionStatus::Pending)));

		match &dest {
			| Destination::Appservice(id) => sending.cleanup_events(Some(id), None, None).await,
			| Destination::Push(user_id, push_key) =>
				sending
					.cleanup_events(None, Some(user_id), Some(push_key))
					.await,
			| Destination::Federation(_) => unreachable!("fixture has no federation destination"),
		}?;

		assert!(
			active
				.get(&old.0)
				.await
				.is_err_and(|error| error.is_not_found())
		);

		let successor = enqueue(sending, &dest, SendingEvent::Pdu(pdu_id(2)));
		let events = sending
			.select_events(&dest, [successor.clone()].into(), &mut statuses)
			.await?;

		assert_eq!(events, Selection::Events(vec![successor.clone()]));
		assert!(matches!(statuses.get(&dest), Some(TransactionStatus::Running { tries: 0 })));
		active.exists(&successor.0).await?;
		assert!(
			queued
				.get(&successor.0)
				.await
				.is_err_and(|error| error.is_not_found())
		);

		active.remove(&successor.0);
	}

	Ok(())
}

#[tokio::test]
async fn delete_retry_clears_active_push_before_reuse() -> Result {
	let Some(fixture) = fixture(false, -1).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let pusher = &services.pusher;
	let sending = &services.sending;
	let active = &sending.db.db["servercurrentevent_data"];
	let user = alice();
	let device = device_id!("ALICEDEVICE");
	let pushkey = "delete-retry";
	let dest = Destination::Push(user.to_owned(), pushkey.into());
	let lookup = || pusher.get_pusher(user, pushkey);

	create_devices(&services.users, user, &[device]).await?;
	assert!(lookup().await.is_missing());

	let old = enqueue(sending, &dest, SendingEvent::Pdu(pdu_id(1)));
	let lookup_active = || active.get(&old.0);

	sending.db.mark_as_active(once(&old));
	lookup_active().await.expect("old push is active");

	let delete = from_value(json!({
		"app_id": "app.a",
		"pushkey": pushkey,
		"kind": null,
	}))?;

	pusher.set_pusher(user, device, &delete).await?;
	assert!(lookup_active().await.is_missing());

	let register = from_value(json!({
		"kind": "http",
		"app_id": "app.b",
		"pushkey": pushkey,
		"app_display_name": "Tuwunel Test",
		"device_display_name": "Phone",
		"lang": "en",
		"data": { "url": "https://push.example.org/_matrix/push/v1/notify" },
		"append": false,
	}))?;

	pusher.set_pusher(user, device, &register).await?;
	assert_eq!(lookup().await?.ids.app_id, "app.b");
	assert!(lookup_active().await.is_missing());

	Ok(())
}
