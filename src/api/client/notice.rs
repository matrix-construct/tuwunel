use ruma::{
	OwnedUserId, RoomId, RoomVersionId, UserId,
	events::{StateEventType, TimelineEventType, tag::TagName},
	serde::Raw,
};
use serde::{Deserialize, Serialize};
use tuwunel_core::{Err, Result};
use tuwunel_matrix::{Event, StateKey, pdu::PduBuilder};
use tuwunel_service::Services;

#[derive(Serialize)]
struct CreateContent {
	room_version: RoomVersionId,

	#[serde(flatten)]
	mark: Mark,
}

/// What a creation event says about whose notice room it opens.
///
/// The event cannot be edited, so the room stays its recipient's whatever
/// becomes of their tags.
#[derive(Deserialize, Serialize)]
struct Mark {
	#[serde(rename = "org.tuwunel.server_notice")]
	recipient: Option<OwnedUserId>,
}

/// Refuses a user rejecting the invite to their server-notice room.
///
/// A user who has joined that room may leave it.
#[tracing::instrument(level = "trace", skip_all)]
pub(crate) async fn check_notice_rejection(
	services: &Services,
	user_id: &UserId,
	room_id: &RoomId,
) -> Result {
	if services
		.state_cache
		.is_invited(user_id, room_id)
		.await
		&& is_notice_room(services, user_id, room_id).await?
	{
		return Err!(Request(CannotLeaveServerNoticeRoom("You cannot reject this invite")));
	}

	Ok(())
}

/// Tests whether a room is the target user's server-notice room.
///
/// The admin room is excluded first, since the marker check also accepts it
/// whenever the target's stored tag on it is `m.server_notice`, as the default
/// admin room tag writes.
#[tracing::instrument(level = "trace", skip_all)]
async fn is_notice_room(services: &Services, target: &UserId, room_id: &RoomId) -> Result<bool> {
	if services.admin.is_admin_room(room_id).await {
		return Ok(false);
	}

	room_is_notice(services, target, room_id).await
}

/// Checks server membership, the immutable room creator, and whom the room is
/// for.
///
/// The creation event names the recipient, whatever anyone's tags say. A room
/// whose creation event names nobody was made by an earlier release or by hand,
/// and is the target's when they carry the `m.server_notice` tag on it.
///
/// The admin room also passes whenever the target's stored tag on it is
/// `m.server_notice`, so a caller must exclude it. Lookup failures propagate.
#[tracing::instrument(level = "trace", skip_all)]
pub async fn room_is_notice(
	services: &Services,
	target: &UserId,
	room_id: &RoomId,
) -> Result<bool> {
	if !services
		.state_cache
		.is_joined(&services.globals.server_user, room_id)
		.await
	{
		return Ok(false);
	}

	let create = services
		.state_accessor
		.room_state_get(room_id, &StateEventType::RoomCreate, "")
		.await?;

	if create.sender() != services.globals.server_user {
		return Ok(false);
	}

	if let Some(recipient) = create.get_content::<Mark>()?.recipient {
		return Ok(recipient == target);
	}

	services
		.account_data
		.has_room_tag(target, room_id, &TagName::ServerNotice)
		.await
}

/// Builds the creation event of a user's server-notice room.
///
/// It names the recipient, by which [`room_is_notice`] knows the room.
pub fn notice_create_event(recipient: &UserId) -> Result<PduBuilder> {
	let create = CreateContent {
		room_version: RoomVersionId::V11,
		mark: Mark { recipient: Some(recipient.to_owned()) },
	};

	let content = Raw::new(&create)?.cast_ref_unchecked().clone();

	Ok(PduBuilder {
		event_type: TimelineEventType::RoomCreate,
		content,
		state_key: Some(StateKey::new()),
		..Default::default()
	})
}
