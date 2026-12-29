//! What a former member reads once their membership changes again.
//!
//! The end of their last join bounds the history and the state, whatever
//! happens to their membership afterwards.

use reqwest::StatusCode;
use serde_json::json;
use tuwunel_core::{
	Error, Result, implement,
	ruma::{OwnedUserId, RoomId, UserId},
};
use tuwunel_service::Services;

use super::{
	NAME_PATH,
	client::{Client, register},
	events,
	membership::room_path,
	view::{Room, as_of_the_kick, texts},
};

const KNOCKER_TOKEN: &str = "state-departed-member-knocker-access-token";
const INVITED_TOKEN: &str = "state-departed-member-invited-access-token";
const REBANNED_TOKEN: &str = "state-departed-member-rebanned-access-token";
const UNBANNED_TOKEN: &str = "state-departed-member-unbanned-access-token";

const TAG: &str = "u.kept";

pub(super) type Member<'a> = (Client<'a>, OwnedUserId);

/// Four members are kicked, and then each of them has another change.
///
/// One knocks and withdraws, one is invited and declines, one is banned, and
/// one is banned and unbanned. Each reads the room as of their kick on every
/// route: once kicked, while the knock and the invite are pending, and at the
/// end. A tag saved after the kick stays readable throughout.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn departed_again(
	services: &Services,
	owner: &Client<'_>,
	newcomer: &UserId,
) -> Result {
	let member = async |name, token| {
		let user_id = register(services, name, token).await?;

		Ok::<Member<'_>, Error>((Client { services, base: owner.base, token }, user_id))
	};

	let members = [
		member("stateknocker", KNOCKER_TOKEN).await?,
		member("stateinvited", INVITED_TOKEN).await?,
		member("staterebanned", REBANNED_TOKEN).await?,
		member("stateunbanned", UNBANNED_TOKEN).await?,
	];

	let room = owner
		.kick_from_new_room(&members, newcomer)
		.await?;

	let [knocker, invited, rebanned, unbanned] = &members;

	reads_as_of_the_kick(&members, &room, "once kicked").await?;
	save_tag(rebanned, &room).await?;
	reads_own_tag(rebanned, &room, "once kicked").await?;

	knocker.0.knock(&room.id).await?;
	owner
		.act_on(&room.id, "invite", &invited.1)
		.await?;

	reads_as_of_the_kick([knocker, invited], &room, "while pending").await?;

	knocker.0.act(&room.id, "leave").await?;
	invited.0.act(&room.id, "leave").await?;

	for (_, member_id) in [rebanned, unbanned] {
		owner.act_on(&room.id, "ban", member_id).await?;
	}

	owner
		.act_on(&room.id, "unban", &unbanned.1)
		.await?;

	reads_as_of_the_kick(&members, &room, "departed again").await?;
	reads_own_tag(rebanned, &room, "banned after the kick").await?;
	rejoin(owner, unbanned, &room).await?;
	forget_and_decline(owner, invited, &room).await
}

/// Kick members from a new room.
///
/// A message precedes their joins, and another their kicks. Afterwards the
/// room gets a message, a new name and an invited newcomer.
#[implement(Client, params = "<'_>")]
pub(super) async fn kick_from_new_room(
	&self,
	members: &[Member<'_>],
	newcomer: &UserId,
) -> Result<Room> {
	let knocking = json!({
		"type": "m.room.join_rules",
		"state_key": "",
		"content": { "join_rule": "knock" },
	});

	let id = self
		.create_room(&json!({
			"preset": "private_chat",
			"name": "before",
			"initial_state": [knocking],
		}))
		.await?;

	let early = self.send_text(&id, "early", "early").await?;

	for (member, member_id) in members {
		self.admit(&id, member, member_id).await?;
	}

	self.send_text(&id, "during", "during").await?;

	let before_kick = self.services.globals.current_count();

	for (_, member_id) in members {
		self.act_on(&id, "kick", member_id).await?;
	}

	let after_kick = self.services.globals.current_count();
	let late = self.send_text(&id, "after", "after").await?;

	self.set_name(&id, "after").await?;
	self.act_on(&id, "invite", newcomer).await?;

	Ok(Room {
		id,
		early,
		late,
		newcomer: newcomer.to_owned(),
		before_kick,
		after_kick,
	})
}

#[implement(Client, params = "<'_>")]
pub(super) async fn knock(&self, room_id: &RoomId) -> Result {
	self.post(&format!("knock/{room_id}"), &json!({}))
		.await
		.map(drop)
}

async fn reads_as_of_the_kick<'a, Members>(members: Members, room: &Room, when: &str) -> Result
where
	Members: IntoIterator<Item = &'a Member<'a>>,
{
	for (member, member_id) in members {
		assert_eq!(member.view(room).await?, as_of_the_kick(), "{when}: {member_id}");
	}

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn save_tag((member, member_id): &Member<'_>, room: &Room) -> Result {
	let path = room_path(&room.id, &format!("tags/{TAG}"));

	member
		.put(&format!("user/{member_id}/{path}"), &json!({}))
		.await
		.map(drop)
}

/// The kick ends the room's history for a former member, not their own data.
///
/// `/initialSync` returns the tag they saved afterwards, beside messages that
/// stop at the kick.
#[tracing::instrument(level = "debug", skip_all)]
async fn reads_own_tag((member, _): &Member<'_>, room: &Room, when: &str) -> Result {
	let initial = member
		.get(&room_path(&room.id, "initialSync"))
		.await?;

	let tagged = events(&initial["account_data"])
		.filter(|event| event["type"] == "m.tag")
		.any(|event| event["content"]["tags"][TAG].is_object());

	let messages = texts(&initial["messages"]["chunk"]);

	assert!(tagged, "{when}: the tag is missing: {}", initial["account_data"]);
	assert_eq!(messages, ["before", "early", "during"], "{when}");

	Ok(())
}

/// A new join opens the whole room, and the next kick is the new bound.
///
/// What the user read before that kick is what they read afterwards, though the
/// room has another message and another name by then.
async fn rejoin(owner: &Client<'_>, (member, member_id): &Member<'_>, room: &Room) -> Result {
	owner.admit(&room.id, member, member_id).await?;

	let rejoined = member.view(room).await?;

	owner.act_on(&room.id, "kick", member_id).await?;
	owner.send_text(&room.id, "last", "last").await?;
	owner.set_name(&room.id, "last").await?;

	assert_eq!(rejoined.texts, ["after", "after", "during", "early", "before"]);
	assert_eq!(rejoined.names, [(); 3].map(|()| Some("after".to_owned())));
	assert_eq!(rejoined.newcomer.as_deref(), Some("invite"));
	assert_eq!(rejoined.late_event, StatusCode::OK);
	assert_eq!(rejoined.late_context, StatusCode::OK);
	assert_eq!(member.view(room).await?, rejoined, "the second kick is not the bound");

	Ok(())
}

/// A user who forgot the room gets nothing back by declining an invite.
///
/// The invite removes the tombstone, and the decline would otherwise read as
/// the end of their last join.
async fn forget_and_decline(
	owner: &Client<'_>,
	(member, member_id): &Member<'_>,
	room: &Room,
) -> Result {
	member.act(&room.id, "forget").await?;
	owner
		.act_on(&room.id, "invite", member_id)
		.await?;

	member.act(&room.id, "leave").await?;

	let path = |endpoint: &str| room_path(&room.id, endpoint);
	let early = member
		.status(&path(&format!("event/{}", room.early)))
		.await?;

	let context = member
		.status(&path(&format!("context/{}", room.early)))
		.await?;

	let name = member.status(&path(NAME_PATH)).await?;

	assert_eq!(early, StatusCode::NOT_FOUND, "history from before the join is back");
	assert_eq!(context, StatusCode::NOT_FOUND, "its context is back");
	assert!(!name.is_success(), "the room's state is back");

	Ok(())
}
