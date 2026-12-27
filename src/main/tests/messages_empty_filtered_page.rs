#![cfg(test)]

use serde_json::{Value, json};
use tuwunel_core::{Result, ruma::events::TimelineEventType};
use tuwunel_matrix::Event;
use tuwunel_service::Services;

use self::{
	client::{Client, register},
	fixture::boot,
	query::query_path,
};

mod client;
mod fixture;

#[path = "client/query.rs"]
mod query;

#[path = "client/get.rs"]
mod get;

const ACCESS_TOKEN: &str = "messages-empty-filtered-page-access-token";
const EXCLUDED_FILTER: &str = r#"{"types":["com.example.never"]}"#;
const PATTERN_FILTER: &str = r#"{"types":["m.room.hist*"]}"#;

/// Keeps exhausted backward pagination advancing to the local edge.
///
/// Removing the create event's timeline row models a partial local room whose
/// oldest surviving event can trigger backfill. The test covers a short local
/// tail, a fully filtered tail, and a failed backfill at that edge.
#[test]
fn exhausted_backward_page_uses_scanned_edge() -> Result {
	boot("messages-empty-page", [], exercise)
}

async fn exercise(services: &Services, base: &str) -> Result {
	register(services, "messagesemptypage", ACCESS_TOKEN).await?;

	let client = Client { services, base, token: ACCESS_TOKEN };

	let room = client
		.create_room(&json!({
			"preset": "private_chat",
			"initial_state": [{
				"type": "m.room.history_visibility",
				"state_key": "",
				"content": {"history_visibility": "world_readable"},
			}],
		}))
		.await?;

	let (_, create) = services
		.timeline
		.first_item_in_room(&room)
		.await?;

	assert_eq!(*create.event_type(), TimelineEventType::RoomCreate);

	let create_pdu_id = services
		.timeline
		.get_pdu_id(&create.event_id)
		.await?;

	services
		.db
		.get("pduid_pdu")?
		.remove(&create_pdu_id);

	services.clear_cache().await;

	let (first_count, first_pdu) = services
		.timeline
		.first_item_in_room(&room)
		.await?;

	assert_ne!(*first_pdu.event_type(), TimelineEventType::RoomCreate);

	// An exhausted backward page ends at the position before its oldest row.
	let expected_end = first_count
		.into_signed()
		.saturating_sub(1)
		.to_string();

	let tail = messages(&client, room.as_str(), &[("dir", "b"), ("limit", "100")]).await?;
	let chunk = tail["chunk"]
		.as_array()
		.expect("messages response chunk");

	assert!(chunk.first().is_some_and(Value::is_object));
	assert!(chunk.len() < 100);
	assert_eq!(tail["end"].as_str(), Some(expected_end.as_str()));

	let filtered_query = [("dir", "b"), ("limit", "100"), ("filter", EXCLUDED_FILTER)];

	let filtered = messages(&client, room.as_str(), &filtered_query).await?;

	assert!(
		filtered["chunk"]
			.as_array()
			.is_some_and(Vec::is_empty)
	);

	assert_eq!(filtered["end"].as_str(), Some(expected_end.as_str()));

	let pattern_query = [("dir", "b"), ("limit", "100"), ("filter", PATTERN_FILTER)];
	let matched = messages(&client, room.as_str(), &pattern_query).await?;
	let matched: Vec<_> = matched["chunk"]
		.as_array()
		.into_iter()
		.flatten()
		.map(|event| &event["type"])
		.collect();

	assert_eq!(matched, ["m.room.history_visibility"]);

	let at_edge_query = [("dir", "b"), ("limit", "100"), ("from", expected_end.as_str())];

	let at_edge = messages(&client, room.as_str(), &at_edge_query).await?;

	assert!(
		at_edge["chunk"]
			.as_array()
			.is_some_and(Vec::is_empty)
	);

	assert!(at_edge.get("end").is_none());

	Ok(())
}

async fn messages(client: &Client<'_>, room: &str, query: &[(&str, &str)]) -> Result<Value> {
	let path = format!("rooms/{room}/messages");

	client.get(&query_path(&path, query)?).await
}
