use axum::extract::State;
use futures::{FutureExt, StreamExt};
use ruma::{
	OwnedMxcUri,
	api::client::membership::{
		get_member_events,
		joined_members::{self, v3::RoomMember},
	},
	events::{StateEventType, room::member::MembershipState},
	serde::default_on_error,
};
use serde::Deserialize;
use tuwunel_core::{
	Err, Result, at, err, is_equal_to, is_not_equal_to,
	utils::{future::OptionFutureExt, option::OptionExt, stream::ReadyExt},
};
use tuwunel_matrix::{Event, PduCount};

use crate::{Ruma, RumaInline};

#[derive(Deserialize)]
struct Membership {
	membership: MembershipState,
}

/// A member as the joined members list shows them.
///
/// A name or avatar of the wrong type is left out, and the member kept.
#[derive(Deserialize)]
struct Member {
	membership: MembershipState,

	#[serde(default, deserialize_with = "default_on_error")]
	displayname: Option<String>,

	#[serde(default, deserialize_with = "default_on_error")]
	avatar_url: Option<OwnedMxcUri>,
}

/// Lists the room's member events at the current state or a token's snapshot.
///
/// Accepts sync `prev_batch`/`next_batch` and `/messages` tokens. With both
/// membership filters given, a member matching either is listed.
/// Visibility is decided from the caller's current membership; Synapse
/// decides it from the state at the token. A former member's snapshot never
/// extends past their departure.
pub(crate) async fn get_member_events_route(
	State(services): State<crate::State>,
	body: RumaInline<get_member_events::v3::Request>,
) -> Result<get_member_events::v3::Response> {
	let denied = "You aren't a member of the room and weren't previously a member of the room.";
	let requester = body.requester();

	if !services
		.state_accessor
		.user_can_see_state_events(requester.user_id, &body.room_id)
		.await
	{
		return Err!(Request(Forbidden("{denied}")));
	}

	let at: Option<PduCount> = body
		.at
		.as_deref()
		.map(str::parse)
		.transpose()
		.map_err(|_| err!(Request(InvalidParam("Invalid `at` token."))))?;

	let state = services
		.state_accessor
		.user_visible_state(requester.user_id, &body.room_id, at)
		.map(|result| result?.ok_or_else(|| err!(Request(Forbidden("{denied}")))))
		.await?;

	let membership = body.membership.as_ref();
	let not_membership = body.not_membership.as_ref();
	let unfiltered = membership.is_none() && not_membership.is_none();
	let membership_filter = |Membership { membership: actual }: &Membership| {
		membership.is_some_and(is_equal_to!(actual))
			|| not_membership.is_some_and(is_not_equal_to!(actual))
	};

	Ok(get_member_events::v3::Response {
		chunk: services
			.state_accessor
			.view_full(state)
			.ready_filter(|((ty, _), _)| *ty == StateEventType::RoomMember)
			.map(at!(1))
			.ready_filter(|pdu| {
				unfiltered
					|| pdu
						.get_content()
						.as_ref()
						.is_ok_and(membership_filter)
			})
			.map(Event::into_pdu)
			.map(|pdu| pdu.served_unfolded_to(Some(requester)))
			.map(Event::into_format)
			.collect()
			.await,
	})
}

/// # `GET /_matrix/client/r0/rooms/{roomId}/joined_members`
///
/// Lists all members of a room.
///
/// - The sender user must be in the room, or the room must be world-readable
/// - Otherwise an appservice needs its sender or a namespaced user joined
pub(crate) async fn joined_members_route(
	State(services): State<crate::State>,
	body: Ruma<joined_members::v3::Request>,
) -> Result<joined_members::v3::Response> {
	// Sequenced, not raced: a member's point get skips the appservice lookup.
	let permitted = services
		.state_accessor
		.user_can_peek(body.sender_user(), &body.room_id)
		.await
		|| body
			.appservice_info
			.as_ref()
			.map_async(|appservice| {
				// A copy taken outside the registry guard must bypass the memo.
				services
					.state_cache
					.appservice_in_room_uncached(&body.room_id, appservice)
			})
			.unwrap_or_default()
			.await;

	if !permitted {
		return Err!(Request(Forbidden("You aren't a member of the room.")));
	}

	Ok(joined_members::v3::Response {
		joined: services
			.state_accessor
			.room_state_full(&body.room_id)
			.ready_filter_map(Result::ok)
			.ready_filter(|((ty, _), _)| *ty == StateEventType::RoomMember)
			.map(at!(1))
			.ready_filter_map(|pdu| {
				let content = pdu.get_content::<Member>().ok()?;

				let matches = content.membership == MembershipState::Join;

				matches.then(|| {
					let sender = pdu.sender().to_owned();
					let member = room_member(content);

					(sender, member)
				})
			})
			.collect()
			.await,
	})
}

fn room_member(Member { displayname, avatar_url, .. }: Member) -> RoomMember {
	RoomMember {
		display_name: displayname,
		avatar_url: avatar_url.filter(|url| !url.as_str().is_empty()),
	}
}
