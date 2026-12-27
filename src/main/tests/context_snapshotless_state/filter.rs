//! The request's filter applies to the state `/context` serves.
//!
//! The replies list their state in no fixed order, so the tests compare sorted
//! keys.

use reqwest::Url;
use serde_json::{Value, json};
use tuwunel_core::{
	Result, implement,
	itertools::Itertools,
	ruma::{EventId, RoomId, UserId},
};

use super::client::{Client, accepted};

/// A filter's types and senders pick the state events.
///
/// The filter most clients send has `lazy_load_members` alone, which still
/// leaves out only the members who sent nothing served.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn filtered_state(
	(owner, owner_id): (&Client<'_>, &UserId),
	(member, member_id): (&Client<'_>, &UserId),
) -> Result {
	let room_id = owner
		.create_room(&json!({ "preset": "private_chat", "topic": "filtered" }))
		.await?;

	owner.admit(&room_id, member, member_id).await?;

	let event_id = owner.send_text(&room_id, "text", "text").await?;
	let state = async |filter| owner.filtered(&room_id, &event_id, &filter).await;
	let all = state(json!({})).await?;
	let topic = state(json!({ "types": ["m.room.topic"] })).await?;
	let pattern = state(json!({ "types": ["m.room.top*"] })).await?;
	let without_topic = state(json!({ "not_types": ["m.room.topic"] })).await?;
	let from_member = state(json!({ "not_senders": [owner_id] })).await?;
	let lazy = state(json!({ "lazy_load_members": true })).await?;
	let member_key = || ("m.room.member".to_owned(), member_id.to_string());
	let topic_key = || ("m.room.topic".to_owned(), String::new());
	let without = |key: (String, String)| -> Vec<_> {
		all.iter()
			.filter(|&held| held.ne(&key))
			.cloned()
			.collect()
	};

	assert!(all.contains(&member_key()) && all.contains(&topic_key()), "{all:?}");
	assert_eq!(topic, [topic_key()], "one type wanted");
	assert_eq!(pattern, [topic_key()], "a pattern of types wanted");
	assert_eq!(without_topic, without(topic_key()), "one type unwanted");
	assert_eq!(from_member, [member_key()], "one sender unwanted");
	assert_eq!(lazy, without(member_key()), "lazily loaded members");

	Ok(())
}

#[implement(Client, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn filtered(
	&self,
	room_id: &RoomId,
	event_id: &EventId,
	filter: &Value,
) -> Result<Vec<(String, String)>> {
	let filter = filter.to_string();
	let url = self.url(&format!("rooms/{room_id}/context/{event_id}"));
	let url = Url::parse_with_params(&url, [("limit", "0"), ("filter", &filter)])?;
	let reply = accepted(self.get_url(url.as_str()).await?).await?;
	let key = |event: &Value| {
		let part = |name: &str| event[name].as_str().map(ToOwned::to_owned);

		part("type").zip(part("state_key"))
	};

	let keys = reply["state"]
		.as_array()
		.into_iter()
		.flatten()
		.filter_map(key)
		.sorted()
		.collect();

	Ok(keys)
}
