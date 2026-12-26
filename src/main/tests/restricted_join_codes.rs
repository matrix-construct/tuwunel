#![cfg(test)]

//! Restricted joins a peer asks this server to authorise, on a booted server.
//!
//! The server plays the joining one as well, so each joiner is a local user
//! whose join arrives over federation, and each case can name an authorising
//! user that no template offered.

use serde_json::{Value, json, value::to_raw_value};
use tuwunel_core::{
	Result, implement,
	ruma::{
		OwnedRoomId, OwnedUserId, RoomId, UserId,
		api::federation::membership::{
			create_join_event::v2::Request as JoinRequest,
			prepare_join_event::v1::Request as MakeJoinRequest,
		},
		events::room::member::{MembershipState, RoomMemberEventContent},
		room_id,
	},
};
use tuwunel_service::{Services, rooms::state_cache::MembershipUpdate};

use self::{
	client::{Client, register, register_account},
	federation::send,
	fixture::boot,
	sign_member::{SignedEvent, sign_member},
	state_cache::membership_update,
	timeline::timelined,
};

mod client;

#[expect(dead_code)] // Only requests the server signs itself are sent.
mod federation;

mod fixture;

#[path = "client/membership.rs"]
mod membership;

#[path = "client/private_room.rs"]
mod private_room;

#[path = "client/state.rs"]
mod state;

#[path = "fixture/sign.rs"]
mod sign;

#[path = "fixture/sign_member.rs"]
mod sign_member;

#[path = "fixture/state_cache.rs"]
mod state_cache;

#[path = "fixture/timeline.rs"]
mod timeline;

const OWNER_TOKEN: &str = "restricted-join-codes-owner-access-token";
const GRANTER_TOKEN: &str = "restricted-join-codes-granter-access-token";
const MEMBER_TOKEN: &str = "restricted-join-codes-member-access-token";
const GUEST_TOKEN: &str = "restricted-join-codes-guest-access-token";

const ACCEPTED: Code = (200, "");
const FORBIDDEN: Code = (403, "M_FORBIDDEN");
const INVALID: Code = (400, "M_INVALID_PARAM");
const UNABLE: Code = (400, "M_UNABLE_TO_AUTHORISE_JOIN");
const UNGRANTED: Code = (400, "M_UNABLE_TO_GRANT_JOIN");

type Code = (u16, &'static str);

/// How a sent join was answered.
///
/// It is the status, the error code, and whether the join is in the timeline
/// afterwards.
type Outcome = (u16, String, bool);

/// The accounts and rooms every case shares.
///
/// The owner made the rooms. The member and the granter are in the allowed
/// room, the guest and the outsider are not, and the stale user was last seen
/// in a room this server has left.
struct Cases<'a> {
	services: &'a Services,
	base: &'a str,

	owner: Client<'a>,
	granter: Client<'a>,
	guest: Client<'a>,

	owner_id: OwnedUserId,
	granter_id: OwnedUserId,
	member_id: OwnedUserId,
	guest_id: OwnedUserId,
	outsider_id: OwnedUserId,
	stale_id: OwnedUserId,

	allowed: OwnedRoomId,
}

/// A restricted join is judged by the allow conditions on both routes, and each
/// refusal says why.
///
/// A user who fails every condition is forbidden. A condition this server
/// cannot check, or an authorising user who may not invite, has its own code, so
/// the joining server can turn to another. No refused join is stored or comes
/// back signed.
#[test]
fn a_refused_restricted_join_says_why() -> Result { boot("restricted-join-codes", [], exercise) }

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	let client = |token| Client { services, base, token };
	let (owner, granter) = (client(OWNER_TOKEN), client(GRANTER_TOKEN));
	let (member, guest) = (client(MEMBER_TOKEN), client(GUEST_TOKEN));

	let owner_id = register(services, "owner", OWNER_TOKEN).await?;
	let granter_id = register(services, "granter", GRANTER_TOKEN).await?;
	let member_id = register(services, "member", MEMBER_TOKEN).await?;
	let allowed = owner.create_private_room().await?;

	owner
		.admit(&allowed, &granter, &granter_id)
		.await?;

	owner.admit(&allowed, &member, &member_id).await?;

	let guest_id = register(services, "guest", GUEST_TOKEN).await?;
	let outsider_id = register_account(services, "outsider", "outsider-password").await?;
	let stale_id = register_account(services, "stale", "stale-password").await?;
	let cases = Cases {
		services,
		base,
		owner,
		granter,
		guest,
		owner_id,
		granter_id,
		member_id,
		guest_id,
		outsider_id,
		stale_id,
		allowed,
	};

	cases.conditions_decide_both_routes().await?;
	cases.a_changed_room_withdraws_the_join().await?;
	cases
		.a_known_membership_neither_bars_nor_admits()
		.await?;

	cases.a_repeated_join_is_not_signed_again().await
}

/// Both routes judge each allow list alike.
///
/// A peer can build a join naming our user without asking for a template, so the
/// second route cannot rest on the first.
#[implement(Cases, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn conditions_decide_both_routes(&self) -> Result {
	let Self { allowed, outsider_id: outsider, .. } = self;
	let left = room_id!("!left:elsewhere.example");
	let count = self.services.globals.next_count();
	let stale_row = MembershipUpdate {
		update_joined_count: false, // this server is not among the room's servers
		..membership_update(left, &self.stale_id, MembershipState::Join, *count)
	};

	self.services
		.state_cache
		.update_membership(stale_row)
		.await?;

	drop(count);

	let room = |id: &RoomId| json!({ "type": "m.room_membership", "room_id": id });
	let custom = json!({ "type": "com.example.condition" });
	let lists = [
		("in none of the rooms", json!([room(allowed)]), outsider, FORBIDDEN),
		("one room unknown here", json!([room(allowed), room(left)]), outsider, UNABLE),
		("last seen in a room we left", json!([room(left)]), &self.stale_id, UNABLE),
		("an empty list", json!([]), outsider, FORBIDDEN),
		(
			"malformed entries",
			json!([5, { "type": "m.room_membership" }]),
			outsider,
			FORBIDDEN,
		),
		("not a list", json!("everyone"), outsider, FORBIDDEN),
		("an unknown condition", json!([custom]), outsider, UNABLE),
		("a room beside an unknown", json!([room(allowed), custom]), outsider, UNABLE),
		("in one of the rooms", json!([custom, room(allowed)]), &self.member_id, ACCEPTED),
	];

	let mut answers = Vec::new();

	for (case, allow, user_id, expected) in &lists {
		let room_id = self.room(&json!({}), allow).await?;
		let template = self.make_join(&room_id, user_id).await?;
		let sent = self
			.join_naming(&room_id, user_id, &self.owner_id)
			.await?;

		let sent = self.send_join(&room_id, &sent).await?;

		answers.push((*case, template, sent, *expected));
	}

	for (case, template, sent, expected) in &answers {
		assert_eq!(
			(template.0, template.1.as_str()),
			*expected,
			"{case}: make_join {answers:#?}"
		);

		assert_eq!(*sent, outcome(*expected), "{case}: send_join {answers:#?}");
	}

	let knock_restricted = json!({
		"room_version": "9",
		"initial_state": [join_rule("knock_restricted", &json!([room(left)]))],
	});

	let version_nine = self.owner.create_room(&knock_restricted).await?;
	let unknown_rule = self.make_join(&version_nine, outsider).await?;

	assert_eq!((unknown_rule.0, unknown_rule.1.as_str()), FORBIDDEN, "a rule of version 10");

	Ok(())
}

/// A room that changed between the two requests refuses the join it offered.
///
/// The authorising user loses the power to invite, then leaves. The join rule
/// then turns to `invite`, which no authorising user can answer.
#[implement(Cases, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn a_changed_room_withdraws_the_join(&self) -> Result {
	let Self {
		owner, granter, granter_id, member_id, ..
	} = self;

	let levels = |granter_level: i64| {
		json!({
			"invite": 50,
			"users": { (granter_id.as_str()): granter_level },
		})
	};

	let options = json!({ "power_level_content_override": levels(50) });
	let room_id = self.room(&options, &self.condition()).await?;
	let powers = async |level| {
		owner
			.put_state(&room_id, "m.room.power_levels", "", &levels(level))
			.await
	};

	owner.admit(&room_id, granter, granter_id).await?;
	powers(50).await?;

	let demoted = self
		.join_naming(&room_id, member_id, granter_id)
		.await?;

	powers(0).await?;

	let demoted = self.send_join(&room_id, &demoted).await?;

	powers(50).await?;

	let departed = self
		.join_naming(&room_id, member_id, granter_id)
		.await?;

	let ruled_out = self
		.join_naming(&room_id, member_id, &self.owner_id)
		.await?;

	granter.act(&room_id, "leave").await?;

	let departed = self.send_join(&room_id, &departed).await?;

	owner
		.put_state(&room_id, "m.room.join_rules", "", &json!({ "join_rule": "invite" }))
		.await?;

	let ruled_out = self.send_join(&room_id, &ruled_out).await?;

	assert_eq!([demoted, departed, ruled_out], [
		outcome(UNGRANTED),
		outcome(UNGRANTED),
		outcome(INVALID)
	]);

	Ok(())
}

/// A join that names our user needs a condition, whatever the user's membership.
///
/// A repeated join is the same event, so the stored one answers it even once the
/// join rule has changed. An invited user who meets a condition is let in. A
/// user who meets none is refused, though invited or already joined: the join
/// cites the room as it was before, where this server's signature would admit
/// them again after a kick.
#[implement(Cases, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn a_known_membership_neither_bars_nor_admits(&self) -> Result {
	let Self {
		owner,
		owner_id,
		member_id,
		granter_id,
		guest_id,
		..
	} = self;

	let room_id = self.room(&json!({}), &self.condition()).await?;
	let join = self
		.join_naming(&room_id, member_id, owner_id)
		.await?;

	let first = self.send_join(&room_id, &join).await?;

	let admitted = self
		.join_naming(&room_id, granter_id, owner_id)
		.await?;

	let unmet = self
		.join_naming(&room_id, guest_id, owner_id)
		.await?;

	owner
		.act_on(&room_id, "invite", granter_id)
		.await?;

	owner.act_on(&room_id, "invite", guest_id).await?;

	let admitted = self.send_join(&room_id, &admitted).await?;
	let invited = self.send_join(&room_id, &unmet).await?;
	let template = self.make_join(&room_id, guest_id).await?;

	self.guest.act(&room_id, "join").await?;

	let joined = self.send_join(&room_id, &unmet).await?;

	owner
		.put_state(&room_id, "m.room.join_rules", "", &json!({ "join_rule": "invite" }))
		.await?;

	let repeated = self.send_join(&room_id, &join).await?;

	assert_eq!(
		[first, repeated, admitted, invited, joined],
		[ACCEPTED, ACCEPTED, ACCEPTED, FORBIDDEN, FORBIDDEN].map(outcome)
	);

	assert_eq!(
		(template.0, template.1.as_str()),
		ACCEPTED,
		"an invited user asks for a template"
	);

	Ok(())
}

/// A repeated join comes back as it was stored, whatever copy repeats it.
///
/// The copy carries another display name, which its event ID does not cover.
/// Signing it would give this server's word on an event whose conditions nobody
/// checked, so it comes back as it was sent when the stored join cannot be read.
#[implement(Cases, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn a_repeated_join_is_not_signed_again(&self) -> Result {
	let Self { services, owner_id, member_id, .. } = self;

	let room_id = self.room(&json!({}), &self.condition()).await?;
	let (event_id, join) = self
		.join_naming(&room_id, member_id, owner_id)
		.await?;

	let mut copy = serde_json::to_value(&join)?;

	copy["content"]["displayname"] = json!("Renamed");

	let copy: SignedEvent = (event_id.clone(), serde_json::from_value(copy)?);
	let first = self
		.answer(&room_id, &(event_id.clone(), join))
		.await?;

	let stored = self.answer(&room_id, &copy).await?;
	let pdu_id = services.timeline.get_pdu_id(&event_id).await?;

	services.db["pduid_pdu"].insert(&pdu_id, "{");

	let unread = self.answer(&room_id, &copy).await?;

	assert_eq!([first.0, stored.0, unread.0], [200; 3], "{} {}", stored.1, unread.1);
	assert_eq!(stored.1["event"], first.1["event"], "not the stored join");
	assert_eq!(unread.1["event"], json!(copy.1), "the copy was signed");

	Ok(())
}

/// Creates a private room under a restricted join rule with this allow list.
///
/// The options join the `createRoom` body.
#[implement(Cases, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn room(&self, options: &Value, allow: &Value) -> Result<OwnedRoomId> {
	let mut body = options.clone();

	body["preset"] = json!("private_chat");
	body["initial_state"] = json!([join_rule("restricted", allow)]);

	self.owner.create_room(&body).await
}

#[implement(Cases, params = "<'_>")]
fn condition(&self) -> Value { json!([{ "type": "m.room_membership", "room_id": self.allowed }]) }

#[implement(Cases, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn make_join(&self, room_id: &RoomId, user_id: &UserId) -> Result<(u16, String)> {
	let version = self
		.services
		.state
		.get_room_version(room_id)
		.await?;

	let request = MakeJoinRequest {
		ver: vec![version],
		..MakeJoinRequest::new(room_id.to_owned(), user_id.to_owned())
	};

	let (status, body) = send(self.services, self.base, request).await?;

	Ok((status, errcode(&serde_json::from_str(&body)?)))
}

/// Builds and signs a user's join that names an authorising user.
///
/// The event cites the room as it is now.
#[implement(Cases, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn join_naming(
	&self,
	room_id: &RoomId,
	user_id: &UserId,
	authoriser: &UserId,
) -> Result<SignedEvent> {
	let content = RoomMemberEventContent {
		join_authorized_via_users_server: Some(authoriser.to_owned()),
		..RoomMemberEventContent::new(MembershipState::Join)
	};

	sign_member(self.services, user_id, room_id, &content).await
}

/// Sends the join and returns how it was answered.
///
/// A refusal that carries an event fails the test, since the event would hold
/// this server's signature.
#[implement(Cases, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn send_join(&self, room_id: &RoomId, join: &SignedEvent) -> Result<Outcome> {
	let (status, body) = self.answer(room_id, join).await?;
	let stored = timelined(self.services, &join.0).await?;

	assert!(status == 200 || body["event"].is_null(), "a refusal carried an event: {body}");

	Ok((status, errcode(&body), stored))
}

#[implement(Cases, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn answer(&self, room_id: &RoomId, (event_id, join): &SignedEvent) -> Result<(u16, Value)> {
	let request = JoinRequest::new(room_id.to_owned(), event_id.clone(), to_raw_value(join)?);
	let (status, body) = send(self.services, self.base, request).await?;

	Ok((status, serde_json::from_str(&body)?))
}

fn outcome((status, errcode): Code) -> Outcome { (status, errcode.to_owned(), status == 200) }

fn join_rule(rule: &str, allow: &Value) -> Value {
	json!({
		"type": "m.room.join_rules",
		"state_key": "",
		"content": { "join_rule": rule, "allow": allow },
	})
}

fn errcode(body: &Value) -> String {
	body["errcode"]
		.as_str()
		.unwrap_or_default()
		.to_owned()
}
