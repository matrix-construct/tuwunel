//! The state `/context` serves is the state after the last event it returns.
//!
//! The limit and what the requester may see decide which event that is.

use serde_json::json;
use tuwunel_core::{Result, ruma::UserId};

use super::{
	client::Client,
	context::{membership_of, topic_of},
};

/// A state event is part of the state served with it, whether it is the event
/// asked for or the last one after it.
///
/// For a former member that last event is their own departure, and the state
/// has them gone, without the topic set later.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn state_after_the_last_event(
	owner: &Client<'_>,
	(member, member_id): (&Client<'_>, &UserId),
) -> Result {
	let room_id = owner
		.create_room(&json!({ "preset": "private_chat", "topic": "first" }))
		.await?;

	owner.admit(&room_id, member, member_id).await?;

	let before = owner
		.send_text(&room_id, "before", "before")
		.await?;

	let changed = owner.set_topic(&room_id, "second").await?;

	let after = owner
		.send_text(&room_id, "after", "after")
		.await?;

	owner.act_on(&room_id, "kick", member_id).await?;
	owner.set_topic(&room_id, "late").await?;
	owner.send_text(&room_id, "late", "late").await?;

	let (_, alone) = owner.context(&room_id, &before, 0).await?;
	let (_, followed) = owner.context(&room_id, &before, 1).await?;
	let (_, asked) = owner.context(&room_id, &changed, 0).await?;
	let (_, unchanged) = owner.context(&room_id, &after, 0).await?;
	let (_, latest) = owner.context(&room_id, &after, 100).await?;
	let (_, departed) = member.context(&room_id, &after, 100).await?;

	assert_eq!(topic_of(&alone), Some("first"), "a message before the change: {alone}");
	assert_eq!(topic_of(&followed), Some("second"), "the change comes last: {followed}");
	assert_eq!(topic_of(&asked), Some("second"), "the change is asked for: {asked}");
	assert_eq!(topic_of(&unchanged), Some("second"), "a message after the change: {unchanged}");
	assert_eq!(topic_of(&latest), Some("late"), "the owner reads to the end: {latest}");
	assert_eq!(topic_of(&departed), Some("second"), "a former member reads on: {departed}");
	assert_eq!(membership_of(&departed, member_id), Some("leave"), "{departed}");

	Ok(())
}
