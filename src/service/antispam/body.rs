//! The request bodies of the module's callbacks, with its exact keys.
//!
//! Every body borrows from the caller, and the request serializes it once.

use std::net::IpAddr;

use ruma::{
	DeviceId, EventId, RoomAliasId, RoomId, UInt, UserId,
	api::federation::membership::RawStrippedState, events::TimelineEventType,
};
use serde::Serialize;
use tuwunel_core::implement;
use tuwunel_matrix::{PduEvent, event::Sticky, pdu::Content};

/// A callback's request body.
///
/// Untagged, so each variant serializes as its fields alone, which are the
/// keys the module sends.
#[derive(Serialize)]
#[serde(untagged)]
pub enum Body<'a> {
	/// `user_may_invite`: who invites whom into which room.
	Invite {
		/// The user sending the invite.
		inviter: &'a UserId,

		/// The user invited.
		invitee: &'a UserId,

		/// The room invited to.
		room_id: &'a RoomId,
	},

	/// `user_may_join_room`: who joins which room.
	Join {
		/// The user joining.
		user: &'a UserId,

		/// The room joined.
		room: &'a RoomId,

		/// Whether the user holds an invite to the room.
		is_invited: bool,
	},

	/// `accept_make_join`: who joins which room, asked only to refuse it.
	MakeJoin {
		/// The user joining.
		user: &'a UserId,

		/// The room joined.
		room: &'a RoomId,
	},

	/// `federated_user_may_invite` and `check_event_for_spam`: the event.
	Event {
		/// The event in the module's form.
		event: EventBody<'a>,
	},

	/// `user_may_create_room`: who creates or upgrades a room.
	CreateRoom {
		/// The user creating the room.
		user_id: &'a UserId,
	},

	/// `user_may_create_room_alias`: who creates which alias.
	CreateRoomAlias {
		/// The user creating the alias.
		user_id: &'a UserId,

		/// The alias created, sent as its string.
		room_alias: &'a RoomAliasId,
	},

	/// `user_may_publish_room`: who publishes which room in the directory.
	PublishRoom {
		/// The user publishing the room.
		user_id: &'a UserId,

		/// The room published.
		room_id: &'a RoomId,
	},

	/// `check_login_for_spam`: who logs in, on which device, from where.
	///
	/// Every key is sent, an absent value as `null`.
	Login {
		/// The user logging in.
		user_id: &'a UserId,

		/// The device the client asked for.
		device_id: Option<&'a DeviceId>,

		/// The device's display name the client asked for.
		initial_display_name: Option<&'a str>,

		/// The client's user agent and address, as the module's list of pairs.
		request_info: [(Option<&'a str>, IpAddr); 1],

		/// The single sign-on provider that authenticated the user.
		auth_provider_id: Option<&'a str>,
	},
}

/// An event as the module sends it: the PDU without its graph, hash and
/// signature fields.
///
/// `unsigned` is never the stored one, whose private keys stay with the
/// sender: an inbound invite carries the room's stripped state there, and
/// any other event an empty object.
#[derive(Serialize)]
pub struct EventBody<'a> {
	content: &'a Content,
	event_id: &'a EventId,
	#[serde(skip_serializing_if = "Option::is_none")]
	sticky: Option<&'a Sticky>,
	#[serde(
		rename = "msc4354_sticky",
		skip_serializing_if = "Option::is_none"
	)]
	sticky_unstable: Option<&'a Sticky>,
	origin_server_ts: UInt,
	#[serde(skip_serializing_if = "Option::is_none")]
	redacts: Option<&'a EventId>,
	room_id: &'a RoomId,
	sender: &'a UserId,
	#[serde(skip_serializing_if = "Option::is_none")]
	state_key: Option<&'a str>,
	#[serde(rename = "type")]
	kind: &'a TimelineEventType,
	unsigned: Unsigned<'a>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum Unsigned<'a> {
	Invite {
		invite_room_state: &'a [RawStrippedState],
	},
	#[expect(
		clippy::empty_enum_variants_with_brackets,
		reason = "the brackets serialize an empty object; a unit variant would be null"
	)]
	Empty {},
}

/// An inbound invite, with the room's stripped state.
///
/// Its event ID is the PDU's own, the ID of the signed invite.
#[implement(EventBody, generics = "<'a>", params = "<'a>")]
#[must_use]
pub fn invite(pdu: &'a PduEvent, invite_room_state: &'a [RawStrippedState]) -> Self {
	Self {
		unsigned: Unsigned::Invite { invite_room_state },
		..Self::new(pdu)
	}
}

/// The event with an empty `unsigned`.
#[implement(EventBody, generics = "<'a>", params = "<'a>")]
#[must_use]
pub fn new(pdu: &'a PduEvent) -> Self {
	Self {
		content: &pdu.content,
		event_id: &pdu.event_id,
		sticky: pdu.sticky.as_ref(),
		sticky_unstable: pdu.sticky_unstable.as_ref(),
		origin_server_ts: pdu.origin_server_ts,
		redacts: pdu.redacts.as_deref(),
		room_id: &pdu.room_id,
		sender: &pdu.sender,
		state_key: pdu.state_key.as_deref(),
		kind: &pdu.kind,
		unsigned: Unsigned::Empty {},
	}
}
