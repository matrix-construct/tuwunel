use std::slice::from_ref;

use ruma::{RoomVersionId, room_id, server_name, user_id};
use serde_json::{json, value::RawValue as RawJsonValue};
use tracing::Level;
use tuwunel_core::{Result, config::Figment};

use super::{
	super::super::{RoomState, StateResponse, admission::SendJoinEvents, complete_state},
	ingest_events, raw_events,
};
use crate::test_utils::{
	Logs, StateEvent, fixture, member_event, public_room, remote_key, remote_signed, state_event,
	with_field,
};

/// A member whose invite was replaced by their join is admitted when either of
/// the two auth chains of a join with omitted members carries that invite.
///
/// Carol's join cites the invite, which is no longer state. Some residents list
/// it only in the send_join chain, others only in the one from `/state`. The
/// full state replaces the reduced one.
#[tokio::test]
async fn omitted_members_are_admitted_from_either_auth_chain() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room_id = room_id!("!omitted:localhost");
	let remote = server_name!("remote.example");
	let carol = user_id!("@carol:remote.example");
	let key = remote_key(services, remote)?;
	let version = RoomVersionId::V11;
	let [(create_id, create), (bob_id, bob), (rules_id, rules)] = public_room(services, room_id)?;
	let (invite_id, invite) = state_event(services, room_id, StateEvent {
		kind: "m.room.member",
		state_key: carol.as_str(),
		content: &json!({ "membership": "invite" }),
		auth_events: &[&create_id, &rules_id, &bob_id],
	})?;

	let join = member_event(room_id, carol, "join", &create_id, &rules_id);
	let join = with_field(join, "auth_events", json!([create_id, rules_id, invite_id]));
	let (join_id, join) = remote_signed(remote, &key, &version, join)?;
	let reduced = [create, bob, rules];
	let without_invite = reduced.as_slice();
	let with_invite = [without_invite, from_ref(&invite)].concat();
	let with_invite = with_invite.as_slice();
	let full = raw_events(&[without_invite, from_ref(&join)].concat())?;
	let chains = [
		("send_join", with_invite, without_invite),
		("/state", without_invite, with_invite),
	];

	let logs = Logs::capture(&[Level::WARN]);

	for (holder, send_join_chain, state_chain) in chains {
		let reduced = RoomState {
			members_omitted: true,
			auth_chain: raw_events(send_join_chain)?,
			state: raw_events(without_invite)?,
			..Default::default()
		};

		let response = complete_state(reduced, StateResponse {
			auth_chain: raw_events(state_chain)?,
			pdus: full.clone(),
		});

		assert!(texts(&response.state).eq(texts(&full)), "{holder}: the full state");

		let state = ingest_events(services, room_id, &version, SendJoinEvents {
			auth_chain: &response.auth_chain,
			state: &response.state,
		})
		.await?;

		assert!(state.values().any(|id| id == &join_id), "{holder}: carol's join is state");
		assert!(state.values().all(|id| id != &invite_id), "{holder}: her invite is not");
		assert_eq!(logs.logged(Level::WARN, &[]), 0, "{holder}: nothing is left waiting");
	}

	Ok(())
}

fn texts(events: &[Box<RawJsonValue>]) -> impl Iterator<Item = &str> {
	events
		.iter()
		.map(AsRef::as_ref)
		.map(RawJsonValue::get)
}
