use std::collections::BTreeMap;

use axum::extract::State;
use ruma::{
	api::client::tag::{create_tag, delete_tag, get_tags},
	events::{
		RoomAccountDataEventType,
		tag::{TagEvent, TagEventContent},
	},
};
use tuwunel_core::Result;

use crate::{Ruma, RumaInline, utils::assert_account_data_owner};

/// # `PUT /_matrix/client/r0/user/{userId}/rooms/{roomId}/tags/{tag}`
///
/// Adds a tag to the room.
///
/// - Inserts the tag into the tag event of the room account data.
pub(crate) async fn update_tag_route(
	State(services): State<crate::State>,
	body: Ruma<create_tag::v3::Request>,
) -> Result<create_tag::v3::Response> {
	assert_account_data_owner(
		body.sender_user(),
		&body.user_id,
		body.appservice_info.as_ref(),
		"You cannot set tags for other users.",
	)?;

	let tag_info = Some(body.tag_info.clone());

	services
		.account_data
		.set_room_tag(&body.user_id, &body.room_id, body.tag.as_str().into(), tag_info)
		.await?;

	Ok(create_tag::v3::Response {})
}

/// # `DELETE /_matrix/client/r0/user/{userId}/rooms/{roomId}/tags/{tag}`
///
/// Deletes a tag from the room.
///
/// - Removes the tag from the tag event of the room account data.
pub(crate) async fn delete_tag_route(
	State(services): State<crate::State>,
	body: Ruma<delete_tag::v3::Request>,
) -> Result<delete_tag::v3::Response> {
	assert_account_data_owner(
		body.sender_user(),
		&body.user_id,
		body.appservice_info.as_ref(),
		"You cannot delete tags for other users.",
	)?;

	services
		.account_data
		.remove_room_tag(&body.user_id, &body.room_id, &body.tag.as_str().into())
		.await?;

	Ok(delete_tag::v3::Response {})
}

/// # `GET /_matrix/client/r0/user/{userId}/rooms/{roomId}/tags`
///
/// Returns tags on the room.
///
/// - Gets the tag event of the room account data.
pub(crate) async fn get_tags_route(
	State(services): State<crate::State>,
	body: RumaInline<get_tags::v3::Request>,
) -> Result<get_tags::v3::Response> {
	assert_account_data_owner(
		body.sender_user(),
		&body.user_id,
		body.appservice_info.as_ref(),
		"You cannot get tags of other users.",
	)?;

	let tags_event = services
		.account_data
		.get_room(&body.room_id, &body.user_id, RoomAccountDataEventType::Tag)
		.await
		.unwrap_or(TagEvent {
			content: TagEventContent { tags: BTreeMap::new() },
		});

	Ok(get_tags::v3::Response { tags: tags_event.content.tags })
}
