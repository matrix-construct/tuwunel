use tuwunel_core::{
	Result, boxed,
	ruma::{
		RoomId, UserId,
		events::{
			StateEventType,
			room::{
				member::{MembershipState, RoomMemberEventContent},
				name::RoomNameEventContent,
			},
		},
	},
};
use tuwunel_matrix::pdu::PduBuilder;
use tuwunel_service::Services;

use super::{
	helpers::{
		append_membership, append_message, append_state, assert_accepts_derived, sign_message,
	},
	states::deliver_sibling,
};
use crate::client::register;

// size firewall
#[boxed]
pub(super) async fn sibling_state_prevs_both_resolve<'a>(
	services: &'a Services,
	user_id: &'a UserId,
	room_id: &'a RoomId,
) -> Result {
	let context = "sibling state prevs";
	let joiner =
		register(services, "siblingjoiner", "state-local-build-access-token-0002").await?;

	append_membership(services, user_id, room_id, &joiner, MembershipState::Invite).await?;

	let parent = append_message(services, user_id, room_id, "sibling parent").await?;
	let joined = RoomMemberEventContent::new(MembershipState::Join);
	let joined = PduBuilder::state(joiner.as_str(), &joined);
	let named = RoomNameEventContent::new("sibling rename".to_owned());
	let named = PduBuilder::state("", &named);
	let join = deliver_sibling(services, joined, &joiner, room_id, &parent).await?;
	let rename = deliver_sibling(services, named, user_id, room_id, &parent).await?;
	let join_before = services.state.pdu_shortstatehash(&join).await?;
	let rename_before = services.state.pdu_shortstatehash(&rename).await?;

	// Both siblings set state over one snapshot, so dropping either fork fails below.
	assert_eq!(join_before, rename_before, "{context} fixture states diverged");

	let (top, top_json) = sign_message(services, &joiner, room_id, "sibling top").await?;

	assert_eq!(top.prev_events.len(), 2, "{context} fixture did not fork");

	// The room's own state now names another rename, so only the prevs lead to theirs.
	append_state(services, user_id, room_id, "sibling later").await?;
	assert_accepts_derived(services, room_id, &top, top_json, context).await?;

	let top_before = services
		.state
		.pdu_shortstatehash(&top.event_id)
		.await?;

	let member = services
		.state_accessor
		.state_get_id(top_before, &StateEventType::RoomMember, joiner.as_str())
		.await?;

	let name = services
		.state_accessor
		.state_get_id(top_before, &StateEventType::RoomName, "")
		.await?;

	assert_eq!(member, join, "{context} lost the join");
	assert_eq!(name, rename, "{context} lost the rename");

	Ok(())
}
