//! What `/sync` sends a former member whose membership changes again.
//!
//! The latest change is announced, and the room's state stays at the end of
//! the last join.

use serde_json::{Value, json};
use tuwunel_core::{
	Result, implement,
	ruma::{RoomId, UserId},
};
use tuwunel_service::Services;

use super::{
	again::Member,
	client::{Client, field, register},
	view::{memberships_of, name_in, texts},
};

const AWAY_TOKEN: &str = "state-departed-member-away-access-token";

/// The left room's part of one sync, reduced to what the test asks about.
///
/// The memberships are those of the user who syncs.
#[derive(Debug, Eq, PartialEq)]
struct Left {
	texts: Vec<String>,
	timeline: Vec<String>,
	name: Option<String>,
	state: Vec<String>,
}

/// A member is kicked, and banned once the room has moved on.
///
/// Whether the client was away for both or saw the kick, the ban is announced,
/// and neither state field moves past the kick. The hidden rename ends the
/// timeline, so a client that missed the kick finds it in the state. After
/// forgetting the room and declining an invite, the user gets their own
/// departure and no more.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn banned_after_the_kick(
	services: &Services,
	owner: &Client<'_>,
	newcomer: &UserId,
) -> Result {
	let away_id = register(services, "stateaway", AWAY_TOKEN).await?;
	let away = Client {
		services,
		base: owner.base,
		token: AWAY_TOKEN,
	};

	let members: [Member<'_>; 1] = [(away, away_id)];
	let room = owner
		.kick_from_new_room(&members, newcomer)
		.await?;

	let [(away, away_id)] = members;

	owner.act_on(&room.id, "ban", &away_id).await?;

	let latest = away.filter(&away_id, 1).await?;
	let none = away.filter(&away_id, 0).await?;
	let short = format!("&filter={latest}");
	let empty = format!("&filter={none}");
	let after = "&org.matrix.msc4222.use_state_after=true";
	let left = async |since, query: &str| away.left(&room.id, &away_id, since, query).await;

	let both = left(room.before_kick, "").await?;
	let both_after = left(room.before_kick, after).await?;
	let both_short = left(room.before_kick, &short).await?;
	let both_empty = left(room.before_kick, &empty).await?;
	let ban = left(room.after_kick, "").await?;
	let ban_after = left(room.after_kick, after).await?;
	let ban_empty = left(room.after_kick, &empty).await?;
	let full = left(room.after_kick, "&full_state=true").await?;
	let initial = left(0, &short).await?;
	let initial_after = left(0, &format!("{short}{after}")).await?;

	assert_eq!(both, view(&["ban"], None, &["leave"]), "away for both");
	assert_eq!(both_after, view(&["ban"], None, &["ban"]), "away for both, state after");
	assert_eq!(both_short, view(&["ban"], None, &["leave"]), "away for both, one event");
	assert_eq!(both_empty, view(&[], None, &["ban"]), "away for both, no events");
	assert_eq!(ban, view(&["ban"], None, &[]), "saw the kick");
	assert_eq!(ban_after, view(&["ban"], None, &["ban"]), "saw the kick, state after");
	assert_eq!(ban_empty, view(&[], None, &["ban"]), "saw the kick, no events");
	assert_eq!(full, view(&["ban"], Some("before"), &["leave"]), "saw the kick, full state");
	assert_eq!(initial, view(&["ban"], Some("before"), &["leave"]), "initial");
	assert_eq!(initial_after, view(&["ban"], Some("before"), &["ban"]), "initial, state after");

	away.act(&room.id, "forget").await?;
	owner.act_on(&room.id, "unban", &away_id).await?;

	owner.act_on(&room.id, "invite", &away_id).await?;

	away.act(&room.id, "leave").await?;

	let forgotten = left(0, &empty).await?;

	assert_eq!(forgotten, view(&[], None, &["leave"]), "declined after forgetting");

	banned_in_an_idle_room(owner, &away, &away_id).await
}

#[implement(Client, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn filter(&self, user_id: &UserId, limit: u32) -> Result<String> {
	let filter = json!({ "room": { "include_leave": true, "timeline": { "limit": limit } } });
	let created = self
		.post(&format!("user/{user_id}/filter"), &filter)
		.await?;

	field(&created, "filter_id").map(Into::into)
}

#[implement(Client, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn left(
	&self,
	room_id: &RoomId,
	user_id: &UserId,
	since: u64,
	query: &str,
) -> Result<Left> {
	let response = self
		.get(&format!("sync?timeout=0&since={since}{query}"))
		.await?;

	let next = field(&response, "next_batch")?;
	let later = self
		.get(&format!("sync?timeout=0&since={next}{query}"))
		.await?;

	let left = &response["rooms"]["leave"][room_id.as_str()];
	let fields = ["state", "org.matrix.msc4222.state_after"];
	let [state, unasked] = if query.contains("use_state_after") {
		[left.get(fields[1]), left.get(fields[0])]
	} else {
		fields.map(|field| left.get(field))
	};

	assert_eq!(unasked, None, "both state fields, or the wrong one: {left}");
	assert_eq!(later["rooms"]["leave"].get(room_id.as_str()), None, "sent twice: {later}");

	assert!(
		state.is_some() || !query.contains("use_state_after"),
		"the field asked for is missing: {left}"
	);

	let state = state.unwrap_or(&Value::Null);

	let own = |list| {
		memberships_of(list, user_id)
			.into_iter()
			.map(Into::into)
			.collect()
	};

	let timeline = &left["timeline"]["events"];
	let state = &state["events"];

	Ok(Left {
		texts: texts(timeline),
		timeline: own(timeline),
		name: name_in(state),
		state: own(state),
	})
}

fn view(timeline: &[&str], name: Option<&str>, state: &[&str]) -> Left {
	let owned = |memberships: &[&str]| {
		memberships
			.iter()
			.copied()
			.map(Into::into)
			.collect()
	};

	Left {
		texts: Vec::new(),
		timeline: owned(timeline),
		name: name.map(Into::into),
		state: owned(state),
	}
}

/// With no hidden state change between the two, the timeline reaches the kick.
///
/// A hidden state event ends a timeline and a hidden message does not, so here
/// both departures are in it and only the message is left out.
#[tracing::instrument(level = "debug", skip_all)]
async fn banned_in_an_idle_room(
	owner: &Client<'_>,
	away: &Client<'_>,
	away_id: &UserId,
) -> Result {
	let room_id = owner
		.create_room(&json!({ "preset": "private_chat" }))
		.await?;

	owner.admit(&room_id, away, away_id).await?;

	let since = owner.services.globals.current_count();

	owner.act_on(&room_id, "kick", away_id).await?;
	owner
		.send_text(&room_id, "between", "between")
		.await?;

	owner.act_on(&room_id, "ban", away_id).await?;

	let left = away.left(&room_id, away_id, since, "").await?;

	assert_eq!(left, view(&["leave", "ban"], None, &[]), "both in the timeline");

	Ok(())
}
