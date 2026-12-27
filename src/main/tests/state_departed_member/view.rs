//! What one user reads of a room, on every route a former member may use.
//!
//! Each of them stops at the end of the user's last join, so one view compares
//! them all.

use reqwest::StatusCode;
use serde_json::Value;
use tuwunel_core::{
	Result, implement,
	ruma::{OwnedEventId, OwnedRoomId, OwnedUserId, UserId},
};

use super::{NAME_PATH, client::Client, events, membership, membership::room_path};

/// A room whose members were kicked, and what happened in it afterwards.
///
/// `late` was sent and `newcomer` invited after the kicks. The two counts are
/// the sync positions right before the kicks and right after them.
pub(super) struct Room {
	pub(super) id: OwnedRoomId,
	pub(super) early: OwnedEventId,
	pub(super) late: OwnedEventId,
	pub(super) newcomer: OwnedUserId,
	pub(super) before_kick: u64,
	pub(super) after_kick: u64,
}

/// One user's reads of a room.
///
/// The texts are the message bodies and room names in `/messages`, latest
/// first. The names come from the keyed state route, `/state` and
/// `/initialSync`, in that order.
#[derive(Debug, Eq, PartialEq)]
pub(super) struct View {
	pub(super) texts: Vec<String>,
	pub(super) names: [Option<String>; 3],
	pub(super) newcomer: Option<String>,
	pub(super) late_event: StatusCode,
	pub(super) late_context: StatusCode,
}

pub(super) fn as_of_the_kick() -> View {
	let before = || Some("before".to_owned());

	let texts = ["during", "early", "before"]
		.map(Into::into)
		.into();

	View {
		texts,
		names: [before(), before(), before()],
		newcomer: None,
		late_event: StatusCode::NOT_FOUND,
		late_context: StatusCode::NOT_FOUND,
	}
}

/// Read a room on every route as this user.
///
/// A refused list or state read is the error; a refused event is a status.
#[implement(Client, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn view(&self, Room { id, late, newcomer, .. }: &Room) -> Result<View> {
	let path = |endpoint: &str| room_path(id, endpoint);
	let messages = self
		.get(&path("messages?dir=b&limit=100"))
		.await?;

	let keyed = self.get(&path(NAME_PATH)).await?;
	let state = self.get(&path("state")).await?;
	let initial = self.get(&path("initialSync")).await?;
	let members = self.get(&path("members")).await?;
	let late_event = self
		.status(&path(&format!("event/{late}")))
		.await?;

	let late_context = self
		.status(&path(&format!("context/{late}?limit=0")))
		.await?;

	let names = [
		keyed["name"].as_str().map(Into::into),
		name_in(&state),
		name_in(&initial["state"]),
	];

	Ok(View {
		texts: texts(&messages["chunk"]),
		names,
		newcomer: membership(&members, newcomer).map(Into::into),
		late_event,
		late_context,
	})
}

pub(super) fn texts(list: &Value) -> Vec<String> {
	events(list)
		.filter_map(|event| {
			let content = &event["content"];

			content["body"]
				.as_str()
				.or_else(|| content["name"].as_str())
		})
		.map(Into::into)
		.collect()
}

pub(super) fn name_in(state: &Value) -> Option<String> {
	events(state)
		.find(|event| event["type"] == "m.room.name")
		.and_then(|event| event["content"]["name"].as_str())
		.map(Into::into)
}

pub(super) fn memberships_of<'a>(list: &'a Value, user_id: &'a UserId) -> Vec<&'a str> {
	events(list)
		.filter(|event| event["state_key"] == user_id.as_str())
		.filter_map(|event| event["content"]["membership"].as_str())
		.collect()
}
