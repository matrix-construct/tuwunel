#![cfg(test)]

//! Tests restricted joins carried by a member state event, on a booted server.
//!
//! A join naming `join_authorised_via_users_server` keeps that user only when
//! the joiner is neither joined nor invited and belongs to a room the allow
//! rule names. Otherwise the server drops the field and room auth decides the
//! join alone, whether the event is sent at once or as a delayed event
//! scheduled while the joiner was still in the room.

use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use tuwunel_core::{
	Result,
	ruma::{
		OwnedUserId, RoomId, UserId,
		events::{
			StateEventType,
			room::member::{MembershipState, RoomMemberEventContent},
		},
		user_id,
	},
};
use tuwunel_service::Services;

use self::{
	client::{Client, field, register},
	fixture::boot,
	membership::room_path,
	restricted::restricted,
};

mod client;
mod fixture;

#[path = "client/membership.rs"]
mod membership;

#[path = "client/put.rs"]
mod put;

#[path = "client/restricted.rs"]
mod restricted;

#[path = "client/state.rs"]
mod state;

type Refusal = (StatusCode, &'static str);

const OWNER: &str = "restricted-join-state-put-owner-token";
const OUTSIDER: &str = "restricted-join-state-put-outsider-token";
const MEMBER: &str = "restricted-join-state-put-member-token";
const LEAVER: &str = "restricted-join-state-put-leaver-token";
const KICKED: &str = "restricted-join-state-put-kicked-token";
const UNSTABLE: &str = "unstable/org.matrix.msc4140/";

const FORBIDDEN: Refusal = (StatusCode::FORBIDDEN, "M_FORBIDDEN");
const INVALID_PARAM: Refusal = (StatusCode::BAD_REQUEST, "M_INVALID_PARAM");

// Long enough that a scheduled join waits for the test to send it.
const DELAY_MS: u64 = 60_000;

/// Keeps a named authorising user only for a joiner the allow rule admits.
///
/// The owner creates every room and so holds the power to invite. Of the
/// joiners, only the member belongs to the room the allow rules name.
#[test]
fn keeps_the_authoriser_only_for_an_admitted_joiner() -> Result {
	boot("restricted-join-state-put", [], exercise)
}

// clippy before 1.94 counts awaited futures as stack
#[rustversion::attr(
	before(1.94),
	allow(clippy::allow_attributes, clippy::large_stack_frames)
)]
#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	let owner_id = register(services, "owner", OWNER).await?;
	let outsider_id = register(services, "outsider", OUTSIDER).await?;
	let member_id = register(services, "member", MEMBER).await?;
	let leaver_id = register(services, "leaver", LEAVER).await?;
	let kicked_id = register(services, "kicked", KICKED).await?;

	let client = |token| Client { services, base, token };
	let owner = client(OWNER);
	let outsider = client(OUTSIDER);
	let member = client(MEMBER);
	let leaver = client(LEAVER);
	let kicked = client(KICKED);

	let allowed = owner
		.create_room(&json!({ "preset": "private_chat" }))
		.await?;

	let room = owner.create_room(&restricted(&allowed)).await?;
	let knock_room = owner
		.create_room(&knock_restricted(&allowed))
		.await?;

	let public = owner
		.create_room(&json!({ "preset": "public_chat" }))
		.await?;

	let unnamed = json!({ "membership": "join" });
	let naming_owner =
		json!({ "membership": "join", "join_authorised_via_users_server": owner_id });

	let naming_remote = json!({
		"membership": "join",
		"join_authorised_via_users_server": "@remote:remote.invalid",
	});

	owner.admit(&allowed, &member, &member_id).await?;

	refused(&outsider, &outsider_id, &room, &naming_owner).await?;
	refused(&outsider, &outsider_id, &knock_room, &naming_owner).await?;
	refused(&outsider, &outsider_id, &room, &unnamed).await?;
	invite_refused(&owner, &owner_id, &room, &outsider_id).await?;
	invite_refused(&owner, &owner_id, &room, user_id!("@invitee:remote.invalid")).await?;
	schedule_refused(&outsider, &outsider_id, &room, &naming_owner, FORBIDDEN).await?;
	schedule_refused(&member, &member_id, &room, &naming_remote, INVALID_PARAM).await?;
	admitted_keeps(&member, &member_id, &owner_id, &room, &naming_owner).await?;
	public_drops(&outsider, &outsider_id, &public, &naming_owner).await?;

	let leaving = schedule_rejoin(&owner, &leaver, &leaver_id, &room, &naming_owner).await?;

	leaver.act(&room, "leave").await?;
	stays_out(&leaver, &leaver_id, &room, &leaving).await?;

	let kicking = schedule_rejoin(&owner, &kicked, &kicked_id, &room, &naming_owner).await?;

	owner.act_on(&room, "kick", &kicked_id).await?;
	stays_out(&kicked, &kicked_id, &room, &kicking).await
}

/// Builds the `createRoom` body of a knock-restricted room admitting `allowed`'s members.
fn knock_restricted(allowed: &RoomId) -> Value {
	let mut body = restricted(allowed);

	body["initial_state"][0]["content"]["join_rule"] = "knock_restricted".into();
	body
}

/// A joiner the allow rule refuses is refused by room auth, named user or not.
///
/// The refusal stores nothing, so the joiner has no membership afterwards.
#[tracing::instrument(level = "debug", skip_all)]
async fn refused(
	client: &Client<'_>,
	user_id: &UserId,
	room: &RoomId,
	content: &Value,
) -> Result {
	let (status, body) = put_member(client, &member_path(room, user_id), content).await?;

	assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
	assert_eq!(body["errcode"], "M_FORBIDDEN", "{body}");
	assert_eq!(membership(client, user_id, room).await, None);

	Ok(())
}

/// An invite naming an authorising user is refused, whoever it invites.
///
/// The field belongs on joins alone, and an invite to another server's user
/// is built apart from the local member checks, so both invitees are covered.
#[tracing::instrument(level = "debug", skip_all)]
async fn invite_refused(
	owner: &Client<'_>,
	owner_id: &UserId,
	room: &RoomId,
	invitee: &UserId,
) -> Result {
	let content = json!({ "membership": "invite", "join_authorised_via_users_server": owner_id });
	let (status, body) = put_member(owner, &member_path(room, invitee), &content).await?;

	assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
	assert_eq!(body["errcode"], "M_BAD_JSON", "{body}");
	assert_eq!(membership(owner, invitee, room).await, None);

	Ok(())
}

/// A delayed join the build would refuse now is refused when it is scheduled.
///
/// The schedule's dry run builds the join as a stored build would, so it
/// answers as the immediate request does.
#[tracing::instrument(level = "debug", skip_all)]
async fn schedule_refused(
	client: &Client<'_>,
	user_id: &UserId,
	room: &RoomId,
	content: &Value,
	(expected, errcode): Refusal,
) -> Result {
	let (status, body) = put_member(client, &delayed_member_path(room, user_id), content).await?;

	assert_eq!(status, expected, "{body}");
	assert_eq!(body["errcode"], errcode, "{body}");
	assert_eq!(membership(client, user_id, room).await, None);

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn put_member(
	client: &Client<'_>,
	path: &str,
	content: &Value,
) -> Result<(StatusCode, Value)> {
	let response = client
		.request(Method::PUT, &client.url(path), content)
		.await?;

	let status = response.status();
	let body = response.json().await?;

	Ok((status, body))
}

/// An admitted joiner keeps the user it names, and a member's later join drops one.
///
/// The later join names a user of another server, which no join it makes
/// needs, so the server drops it rather than refuse the request.
#[tracing::instrument(level = "debug", skip_all)]
async fn admitted_keeps(
	member: &Client<'_>,
	member_id: &UserId,
	owner_id: &UserId,
	room: &RoomId,
	naming_owner: &Value,
) -> Result {
	let unused = json!({
		"membership": "join",
		"join_authorised_via_users_server": "@unused:unused.local",
	});

	member
		.put_state(room, "m.room.member", member_id.as_str(), naming_owner)
		.await?;

	assert_eq!(membership(member, member_id, room).await, Some(MembershipState::Join));
	assert_eq!(authoriser(member, member_id, room).await?, Some(owner_id.to_owned()));

	member
		.put_state(room, "m.room.member", member_id.as_str(), &unused)
		.await?;

	assert_eq!(authoriser(member, member_id, room).await?, None);

	Ok(())
}

/// A join into a public room needs no authorising user, so the one named is dropped.
///
/// The join itself succeeds, and the stored member event carries no such field.
#[tracing::instrument(level = "debug", skip_all)]
async fn public_drops(
	client: &Client<'_>,
	user_id: &UserId,
	room: &RoomId,
	naming_owner: &Value,
) -> Result {
	client
		.put_state(room, "m.room.member", user_id.as_str(), naming_owner)
		.await?;

	assert_eq!(membership(client, user_id, room).await, Some(MembershipState::Join));
	assert_eq!(authoriser(client, user_id, room).await?, None);

	Ok(())
}

/// Admit a guest by invite, then have them schedule their own join naming the owner.
///
/// The guest is joined when the join is scheduled, so every check made then
/// passes; the delay ID is returned for the send.
#[tracing::instrument(level = "debug", skip_all)]
async fn schedule_rejoin(
	owner: &Client<'_>,
	guest: &Client<'_>,
	guest_id: &UserId,
	room: &RoomId,
	naming_owner: &Value,
) -> Result<String> {
	owner.admit(room, guest, guest_id).await?;

	let reply = guest
		.put(&delayed_member_path(room, guest_id), naming_owner)
		.await?;

	field(&reply, "delay_id").map(ToOwned::to_owned)
}

/// A guest no longer in the room sends their scheduled join, and room auth refuses it.
///
/// The send answers with the refusal, and the guest's membership stays a leave.
#[tracing::instrument(level = "debug", skip_all)]
async fn stays_out(
	guest: &Client<'_>,
	guest_id: &UserId,
	room: &RoomId,
	delay_id: &str,
) -> Result {
	let send = guest.client_url(UNSTABLE, &format!("delayed_events/{delay_id}/send"));
	let response = guest.post_url(&send, &json!({})).await?;
	let status = response.status();
	let body: Value = response.json().await?;

	assert_eq!(membership(guest, guest_id, room).await, Some(MembershipState::Leave), "{body}");
	assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
	assert_eq!(body["errcode"], "M_FORBIDDEN", "{body}");

	Ok(())
}

fn delayed_member_path(room: &RoomId, user_id: &UserId) -> String {
	format!("{}?org.matrix.msc4140.delay={DELAY_MS}", member_path(room, user_id))
}

fn member_path(room: &RoomId, user_id: &UserId) -> String {
	room_path(room, &format!("state/m.room.member/{user_id}"))
}

#[tracing::instrument(level = "debug", skip_all)]
async fn membership(
	client: &Client<'_>,
	user_id: &UserId,
	room: &RoomId,
) -> Option<MembershipState> {
	client
		.services
		.state_cache
		.user_membership(user_id, room)
		.await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn authoriser(
	client: &Client<'_>,
	user_id: &UserId,
	room: &RoomId,
) -> Result<Option<OwnedUserId>> {
	let content: RoomMemberEventContent = client
		.services
		.state_accessor
		.room_state_get_content(room, &StateEventType::RoomMember, user_id.as_str())
		.await?;

	Ok(content.join_authorized_via_users_server)
}
