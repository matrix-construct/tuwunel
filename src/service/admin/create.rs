use ruma::{
	RoomId, RoomVersionId,
	events::room::{
		canonical_alias::RoomCanonicalAliasEventContent,
		create::RoomCreateEventContent,
		guest_access::{GuestAccess, RoomGuestAccessEventContent},
		history_visibility::{HistoryVisibility, RoomHistoryVisibilityEventContent},
		join_rules::{JoinRule, RoomJoinRulesEventContent},
		member::{MembershipState, RoomMemberEventContent},
		name::RoomNameEventContent,
		power_levels::RoomPowerLevelsEventContent,
		preview_url::RoomPreviewUrlsEventContent,
		topic::{RoomTopicEventContent, TopicContentBlock},
	},
};
use tuwunel_core::Result;
use tuwunel_matrix::{pdu::PduBuilder, room_version};

use crate::Services;

/// Create the server user.
///
/// This should be the first user on the server and created prior to the
/// admin room.
pub async fn create_server_user(services: &Services) -> Result {
	let server_user = services.globals.server_user.as_ref();

	// Create a user for the server
	services
		.users
		.create(server_user, None, None)
		.await?;

	Ok(())
}

/// Create the admin room.
///
/// Users in this room are considered admins by tuwunel, and the room can be
/// used to issue admin commands by talking to the server user inside it.
pub async fn create_admin_room(services: &Services) -> Result {
	let room_id = RoomId::new_v1(services.globals.server_name());
	let room_version_id = RoomVersionId::V11;

	let room_version_rules = room_version::rules(&room_version_id)?;

	let _short_id = services
		.short
		.get_or_create_shortroomid(&room_id)
		.await?;

	let state_lock = services.state.mutex.lock(&room_id).await;

	// Create a user for the server
	let server_user = services.globals.server_user.as_ref();
	if !services.users.exists(server_user).await {
		create_server_user(services).await?;
	}

	let create = if !room_version_rules
		.authorization
		.use_room_create_sender
	{
		RoomCreateEventContent::new_v1(server_user.into())
	} else {
		RoomCreateEventContent::new_v11()
	};

	let create = RoomCreateEventContent {
		federate: services.config.admin.room.federate,
		predecessor: None,
		room_version: room_version_id,
		..create
	};

	let power_levels = RoomPowerLevelsEventContent {
		users: [(server_user.into(), 69420.into())].into(),
		..Default::default()
	};

	let server_name = &services.config.server_name;
	let name = RoomNameEventContent::new(format!("{server_name} Admin Room"));
	let topic = format!(
		"Manage {server_name} | Run commands prefixed with `!admin` | Run `!admin -h` for help | \
		 Documentation: https://matrix-construct.github.io/tuwunel"
	);

	let topic = RoomTopicEventContent {
		topic_block: TopicContentBlock::default(),
		topic,
	};

	let alias = &services.admin.admin_alias;
	let canonical_alias = RoomCanonicalAliasEventContent {
		alias: Some(alias.clone()),
		alt_aliases: Vec::new(),
	};

	let join = RoomMemberEventContent::new(MembershipState::Join);
	let join_rules = RoomJoinRulesEventContent::new(JoinRule::Invite);
	let visibility = RoomHistoryVisibilityEventContent::new(HistoryVisibility::Shared);
	let guest_access = RoomGuestAccessEventContent::new(GuestAccess::Forbidden);
	let events = [
		PduBuilder::state("", &create),
		PduBuilder::state(server_user.as_str(), &join),
		PduBuilder::state("", &power_levels),
		PduBuilder::state("", &join_rules),
		PduBuilder::state("", &visibility),
		PduBuilder::state("", &guest_access),
		PduBuilder::state("", &name),
		PduBuilder::state("", &topic),
		PduBuilder::state("", &canonical_alias),
	];

	services
		.timeline
		.build_and_append_pdus(events, server_user, &room_id, &state_lock)
		.await?;

	services.alias.set_alias(alias, &room_id).await?;

	let previews = PduBuilder::state("", &RoomPreviewUrlsEventContent { disabled: true });

	services
		.timeline
		.build_and_append_pdus([previews], server_user, &room_id, &state_lock)
		.await
}
