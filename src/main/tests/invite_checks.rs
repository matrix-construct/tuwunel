#![cfg(test)]

use serde_json::{
	Value, json,
	value::{RawValue as RawJsonValue, to_raw_value},
};
use tuwunel_core::{
	Result, err, implement,
	ruma::{
		CanonicalJsonObject, OwnedEventId, OwnedServerName, RoomId, RoomVersionId, UserId,
		api::federation::membership::{
			RawStrippedState, create_invite::v2::Request as InviteRequest,
		},
		events::{
			StateEventType,
			room::member::{MembershipState, RoomMemberEventContent},
		},
		serde::Raw,
	},
};
use tuwunel_matrix::{event::gen_event_id, pdu::PduBuilder};
use tuwunel_service::Services;

use self::{
	client::{Client, register},
	config::amend,
	federation::send,
	fixture::boot,
	sign_pdu::sign_pdu,
};

mod client;
mod fixture;

#[expect(dead_code)] // Only a request signed by the server itself is sent.
mod federation;

#[expect(dead_code)] // Only the direct action is used from the add-on.
#[path = "client/membership.rs"]
mod membership;

#[path = "fixture/config.rs"]
mod config;

#[path = "fixture/sign.rs"]
mod sign;

#[path = "fixture/sign_pdu.rs"]
mod sign_pdu;

const OWNER_TOKEN: &str = "invite-checks-owner-of-the-room-access-token";

/// An event by its ID, as the inviting server sends it.
///
/// A case may change the event and keep the ID, as a faulty server would.
type Signed = (OwnedEventId, Value);

/// The state events sent with an invite.
///
/// Each is a full event, as every server should send them.
type State = Vec<Box<RawJsonValue>>;

/// How an invite was answered.
///
/// It is the status, the error code, and whether the user is invited after it.
type Outcome = (u16, Option<String>, bool);

/// A room this server has left, and the user its former member invites.
///
/// The server plays the inviting one as well, so each case can change what a
/// conforming server would have sent.
struct Room<'a> {
	services: &'a Services,
	base: &'a str,
	invitee: &'a UserId,
	id: &'a RoomId,

	state: State,
}

/// An invite is recorded only as its sender's server signed it.
///
/// Each case offers one invite over the federation route: signed for another
/// event, sent for another server's user, of the wrong format, changed after it
/// was signed, and naming an empty list of servers. The unchanged invite comes after them, so a
/// refusal before it is the change's doing. Sent with a forged state event, it is
/// refused only while the server enforces their validation.
#[test]
fn an_invite_is_checked_before_it_is_recorded() -> Result { boot("invite-checks", [], exercise) }

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	let owner_id = register(services, "invite-checks-owner", OWNER_TOKEN).await?;
	let owner = Client { services, base, token: OWNER_TOKEN };
	let invitee = UserId::parse_with_server_name("invitee", services.globals.server_name())?;
	let id = owner
		.create_room(&json!({ "preset": "public_chat" }))
		.await?;

	let member = |membership| {
		PduBuilder::state(invitee.to_string(), &RoomMemberEventContent::new(membership))
	};

	let invite = signed(services, &owner_id, &id, member(MembershipState::Invite)).await?;
	let ban = signed(services, &owner_id, &id, member(MembershipState::Ban)).await?;
	let create = sent_state(services, &id, &StateEventType::RoomCreate).await?;
	let rules = sent_state(services, &id, &StateEventType::RoomJoinRules).await?;
	let room = Room {
		services,
		base,
		invitee: &invitee,
		id: &id,
		state: vec![to_raw_value(&create)?],
	};

	owner.act(&id, "leave").await?;

	let forged = room
		.offer(changed(&invite, "signatures", ban.1["signatures"].clone()), None)
		.await?;

	let foreign = room
		.offer(changed(&invite, "sender", json!("@owner:elsewhere.example")), None)
		.await?;

	let nowhere = room
		.offer(invite.clone(), Some(Vec::new()))
		.await?;

	let refused = || (400, Some("M_INVALID_PARAM".to_owned()), false);

	assert_eq!([&forged.0, &foreign.0, &nowhere.0], [&refused(), &refused(), &refused()]);

	let cited = &invite.1["prev_events"][0];
	let misshapen = [
		("depth", json!(-1), (400, "M_INVALID_PARAM")),
		("prev_events", json!([[cited, { "sha256": "hash" }]]), (400, "M_INVALID_PARAM")),
		("prev_events", json!(vec![cited; 21]), (413, "M_TOO_LARGE")),
		("auth_events", json!(vec![cited; 11]), (413, "M_TOO_LARGE")),
	];

	for (key, value, (status, errcode)) in misshapen {
		let (outcome, answer) = room
			.offer(signed_anew(services, changed(&invite, key, value))?, None)
			.await?;

		assert_eq!(outcome, (status, Some(errcode.to_owned()), false), "{answer}");
		assert!(
			answer["error"]
				.as_str()
				.is_some_and(|e| e.contains(key)),
			"{key}: {answer}"
		);
	}

	let content = json!({ "membership": "invite", "reason": "changed on the way" });
	let (altered, answer) = room
		.offer(changed(&invite, "content", content), None)
		.await?;

	assert_eq!(altered, (200, None, true), "{answer}");
	assert_eq!(answer["event"]["hashes"], invite.1["hashes"], "the event has another ID");
	assert_eq!(room.stored_content().await?, json!({ "membership": "invite" }));

	let (unchanged, answer) = room.offer(invite.clone(), None).await?;

	assert_eq!(unchanged, (200, None, true), "{answer}");

	let mut forged = rules.clone();

	forged["signatures"] = create["signatures"].clone();

	// The invitee is shown the genuine event alone, and the forged one counts all the same.
	let state = vec![to_raw_value(&create)?, to_raw_value(&rules)?, to_raw_value(&forged)?];
	let room = Room { state, ..room };
	let (tolerated, answer) = room.offer(invite.clone(), None).await?;

	amend(services, |mut config| {
		config
			.federation
			.enforce_stripped_state_pdu_validation = true;

		config
	})?;

	let (enforced, refusal) = room.offer(invite, None).await?;

	assert_eq!(tolerated.0, 200, "{answer}");
	assert_eq!((enforced.0, enforced.1.as_deref()), (400, Some("M_INVALID_PARAM")), "{refusal}");

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn signed(
	services: &Services,
	sender: &UserId,
	room_id: &RoomId,
	builder: PduBuilder,
) -> Result<Signed> {
	let (event_id, event) = sign_pdu(services, sender, room_id, builder).await?;

	Ok((event_id, serde_json::from_str(event.get())?))
}

#[tracing::instrument(level = "debug", skip_all)]
async fn sent_state(
	services: &Services,
	room_id: &RoomId,
	kind: &StateEventType,
) -> Result<Value> {
	let event = services
		.state_accessor
		.room_state_get(room_id, kind, "")
		.await?;

	let json = services
		.timeline
		.get_pdu_json(&event.event_id)
		.await?;

	let pdu = services
		.federation
		.format_pdu_into(json, None)
		.await;

	Ok(serde_json::from_str(pdu.get())?)
}

fn changed((event_id, event): &Signed, key: &str, value: Value) -> Signed {
	let mut event = event.clone();

	event[key] = value;

	(event_id.clone(), event)
}

/// Hashes and signs a changed event.
///
/// Nothing but the change is then wrong with it.
fn signed_anew(services: &Services, (_, event): Signed) -> Result<Signed> {
	let mut event: CanonicalJsonObject = serde_json::from_value(event)?;

	services
		.server_keys
		.hash_and_sign_event(&mut event, &RoomVersionId::V12)?;

	Ok((gen_event_id(&event, &RoomVersionId::V12)?, serde_json::to_value(event)?))
}

/// Offers the user an invite, as the inviting server does.
///
/// The answer comes back with whether the user is invited once it is given.
#[implement(Room, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn offer(
	&self,
	(event_id, event): Signed,
	via: Option<Vec<OwnedServerName>>,
) -> Result<(Outcome, Value)> {
	let invite_room_state = self
		.state
		.iter()
		.cloned()
		.map(RawStrippedState::Pdu)
		.collect();

	let request = InviteRequest {
		room_id: self.id.to_owned(),
		event_id,
		room_version: RoomVersionId::V12,
		event: to_raw_value(&event)?,
		invite_room_state,
		via,
	};

	let (status, body) = send(self.services, self.base, request).await?;
	let body: Value = serde_json::from_str(&body)?;
	let errcode = body["errcode"].as_str().map(ToOwned::to_owned);
	let invited = self
		.services
		.state_cache
		.is_invited(self.invitee, self.id)
		.await;

	Ok(((status, errcode, invited), body))
}

/// The content of the user's own invite, as their client is shown it.
///
/// The state stored with an invite holds the user's membership beside the room's
/// events, found by its state key.
#[implement(Room, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn stored_content(&self) -> Result<Value> {
	self.services
		.state_cache
		.invite_state(self.invitee, self.id)
		.await?
		.iter()
		.map(Raw::deserialize_as_unchecked)
		.find(|event| {
			event
				.as_ref()
				.is_ok_and(|event: &Value| event["state_key"] == self.invitee.as_str())
		})
		.ok_or_else(|| err!("the stored invite lacks the user's membership"))?
		.map(|event| event["content"].clone())
		.map_err(Into::into)
}
