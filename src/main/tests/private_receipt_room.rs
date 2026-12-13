#![cfg(test)]

mod client;
mod fixture;

#[path = "client/event.rs"]
mod event;

#[path = "client/put.rs"]
mod put;

use futures::TryFutureExt;
use serde_json::{Value, json};
use tuwunel_core::{
	Result,
	ruma::{EventId, OwnedEventId, RoomId, UserId, event_id},
};
use tuwunel_service::Services;

use self::{
	client::{Client, register},
	fixture::boot,
};

const TOKEN: &str = "private-receipt-room-regression-token";

#[test]
fn private_receipts_reject_events_from_another_room() -> Result {
	boot(
		"private-receipt-room",
		["presence.allow_local=false", "presence.allow_outgoing=false"],
		foreign_room_receipts,
	)
}

async fn foreign_room_receipts(services: &Services, base: &str) -> Result {
	let user = register(services, "receiptroom", TOKEN).await?;
	let client = Client { services, base, token: TOKEN };
	let room = client.create_room(&json!({})).await?;
	let foreign = client.create_room(&json!({})).await?;
	let local_event = message(&client, &room).await?;

	let foreign_event = message(&client, &foreign).await?;

	let before = private_count(services, &room, &user).await?;

	assert!(private_count(services, &foreign, &user).await? > before);

	let unknown = event_id!("$unknown:localhost");
	let unknown = assert_receipt_status(&client, &room, unknown, 404).await?;
	let foreign = assert_receipt_status(&client, &room, &foreign_event, 404).await?;

	assert_eq!(foreign, unknown);
	assert_eq!(unknown.0["errcode"], "M_NOT_FOUND");
	assert_eq!(unknown.1["errcode"], "M_NOT_FOUND");
	assert_eq!(private_count(services, &room, &user).await?, before);
	assert_receipt_status(&client, &room, &local_event, 200).await?;
	assert_eq!(private_count(services, &room, &user).await?, before);
	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn message(client: &Client<'_>, room: &RoomId) -> Result<OwnedEventId> {
	client
		.send_text(room, "receipt-room", "private receipt room check")
		.await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn assert_receipt_status(
	client: &Client<'_>,
	room: &RoomId,
	event: &EventId,
	status: u16,
) -> Result<(Value, Value)> {
	let path = format!("rooms/{room}/receipt/m.read.private/{event}");
	let receipt = client
		.post_url(&client.url(&path), &json!({}))
		.await?;

	assert_eq!(receipt.status().as_u16(), status);

	let receipt = receipt.json().await?;
	let path = format!("rooms/{room}/read_markers");
	let markers = client
		.post_url(&client.url(&path), &json!({ "m.read.private": event }))
		.await?;

	assert_eq!(markers.status().as_u16(), status);

	let markers = markers.json().await?;

	Ok((receipt, markers))
}

async fn private_count(services: &Services, room: &RoomId, user: &UserId) -> Result<u64> {
	services
		.read_receipt
		.private_read_get_count(room, user)
		.map_ok(|(count, _)| count)
		.await
}
