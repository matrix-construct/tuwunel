//! A remote join completed against the state its send_join response admitted.

use std::{collections::HashMap, iter::once};

use ruma::{
	CanonicalJsonObject, OwnedEventId, RoomId, RoomVersionId, UserId,
	events::{GlobalAccountDataEventType, push_rules::PushRulesEvent},
	push::{AnyPushRuleRef, RuleKind},
	room_id, server_name, user_id,
};
use serde_json::{Value, from_value, json};
use tuwunel_core::{Result, config::Figment};
use tuwunel_database::serialize_key;
use tuwunel_matrix::{
	PduEvent, room::state::resolution::auth_check, room_version::rules as room_version_rules,
};

use super::ingest_response;
use crate::{
	Services,
	rooms::{state::IdMapState, timeline::RoomMutexGuard},
	test_utils::{
		StateEvent, creator_join, fixture, put_disabled_room_rules, remote_key, remote_signed,
		room, room_created, signed, state_event,
	},
};

/// A send_join response drops a forged local join and an event the rules deny,
/// with the events citing each, and the joining user's join still completes.
///
/// Mallory's join for bob follows only the create event, which the rules allow,
/// so only the provenance check refuses it; bob's join for carol, a user of
/// another server, passes that check and the rules deny it. Bob's topic names
/// the first as his membership and his invite of carol names the second as
/// hers. Alice then joins the public room against the admitted state.
#[tokio::test]
async fn forged_and_denied_events_are_dropped_and_the_join_completes() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room_id = room_id!("!completes:localhost");
	let remote = server_name!("remote.example");
	let key = remote_key(services, remote)?;
	let version = RoomVersionId::V11;
	let carol = "@carol:remote.example";
	let [(create_id, create), (join_id, join)] = room(services, room_id)?;
	let (rules_id, rules) = public_join_rules(services, room_id, &create_id, &join_id)?;
	let forged = creator_join(room_id, "@bob:localhost", &create_id);
	let (forged_id, forged) = remote_signed(remote, &key, &version, forged)?;
	let (topic_id, topic) = state_event(services, room_id, StateEvent {
		kind: "m.room.topic",
		state_key: "",
		content: &json!({ "topic": "forged" }),
		auth_events: &[&create_id, &forged_id],
	})?;

	let (denied_id, denied) = state_event(services, room_id, StateEvent {
		kind: "m.room.member",
		state_key: carol,
		content: &json!({ "membership": "join" }),
		auth_events: &[&create_id, &join_id],
	})?;

	let (invite_id, invite) = state_event(services, room_id, StateEvent {
		kind: "m.room.member",
		state_key: carol,
		content: &json!({ "membership": "invite" }),
		auth_events: &[&create_id, &join_id, &denied_id],
	})?;

	let auth_chain = [forged, denied];
	let response = [create, join, rules, topic, invite];
	let state = ingest_response(services, room_id, &auth_chain, &response).await?;

	for (event_id, what) in [
		(&forged_id, "the forged join"),
		(&topic_id, "its dependent"),
		(&denied_id, "the denied join"),
		(&invite_id, "its dependent"),
	] {
		assert!(!services.timeline.pdu_exists(event_id).await, "{what} is dropped");
	}

	let alice_join = alice_join(services, room_id, &create_id, &rules_id)?;

	complete_join(services, room_id, &state, alice_join).await?;

	let joined = services
		.state_cache
		.is_joined(user_id!("@alice:localhost"), room_id)
		.await;

	assert!(joined, "alice joins");

	Ok(())
}

/// A public room's join rules, authorized by its create event and its
/// creator's join.
fn public_join_rules(
	services: &Services,
	room_id: &RoomId,
	create_id: &OwnedEventId,
	join_id: &OwnedEventId,
) -> Result<(OwnedEventId, Value)> {
	state_event(services, room_id, StateEvent {
		kind: "m.room.join_rules",
		state_key: "",
		content: &json!({ "join_rule": "public" }),
		auth_events: &[create_id, join_id],
	})
}

/// `@alice:localhost`'s signed v11 join of a public room, following its join
/// rules.
fn alice_join(
	services: &Services,
	room_id: &RoomId,
	create_id: &OwnedEventId,
	rules_id: &OwnedEventId,
) -> Result<(OwnedEventId, Value)> {
	let alice = "@alice:localhost";
	let join = json!({
		"type": "m.room.member",
		"state_key": alice,
		"content": { "membership": "join" },
		"room_id": room_id,
		"sender": alice,
		"origin_server_ts": 1,
		"depth": 3,
		"prev_events": [rules_id],
		"auth_events": [create_id, rules_id],
	});

	signed(services, &RoomVersionId::V11, join)
}

/// Completes a v11 remote join as `join_remote` does once the response is in.
///
/// `state` is what the response admitted, and the joining event must pass the
/// rules against it. The join uses the installed pre-join snapshot as its
/// base.
async fn complete_join(
	services: &Services,
	room_id: &RoomId,
	state: &HashMap<u64, OwnedEventId>,
	(event_id, event): (OwnedEventId, Value),
) -> Result {
	let rules = room_version_rules(&RoomVersionId::V11)?;
	let (pdu, event) = federation_pdu(room_id, (event_id, event))?;
	let ids = IdMapState { services, ids: state };

	auth_check(&rules, &pdu, &*services.timeline, ids)
		.await?
		.into_result()?;

	let _shortroomid = services
		.short
		.get_or_create_shortroomid(room_id)
		.await;

	let state_lock = services.state.mutex.lock(room_id).await;

	let before = services
		.membership
		.apply_send_join_state(room_id, state, &state_lock)
		.await?;

	let join_state = services
		.state
		.prepare_local_state_on(&pdu, before)
		.await?;

	services
		.timeline
		.append_local_pdu(&pdu, event, once(&*pdu.event_id), join_state, &state_lock)
		.await?;

	Ok(())
}

fn federation_pdu(
	room_id: &RoomId,
	(event_id, event): (OwnedEventId, Value),
) -> Result<(PduEvent, CanonicalJsonObject)> {
	let rules = room_version_rules(&RoomVersionId::V11)?;
	let event = from_value(event)?;

	PduEvent::from_object_federation(room_id, &event_id, event, &rules)
}

/// The caller holds the room's state lock across the state it installed and
/// this append, as the remote join does.
async fn append_over_state(
	services: &Services,
	pdu: &PduEvent,
	event: CanonicalJsonObject,
	state_lock: &RoomMutexGuard,
) -> Result {
	let state = services.state.prepare_local_state(pdu).await?;

	services
		.timeline
		.append_local_pdu(pdu, event, once(&*pdu.event_id), state, state_lock)
		.await?;

	Ok(())
}

/// A local user's remote join into a room upgraded from one holding their
/// disabled room push rule copies the rule, still disabled, keyed by the
/// join's count.
///
/// The response's state is applied first and the user's join appended after,
/// as the remote join does, so the copy comes from the join's append.
#[tokio::test]
async fn a_remote_successor_join_copies_the_push_rule() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room_id = room_id!("!successor:localhost");
	let old = room_id!("!old:localhost");
	let alice = user_id!("@alice:localhost");
	let (create_id, rules_id, response) = successor_room(services, room_id, old)?;
	let state = ingest_response(services, room_id, &[], &response).await?;

	put_disabled_room_rules(services, alice, [old]).await?;

	let alice_join = alice_join(services, room_id, &create_id, &rules_id)?;
	let join_id = alice_join.0.clone();

	complete_join(services, room_id, &state, alice_join).await?;

	let count = services.timeline.get_pdu_count(&join_id).await?;
	let pointer = serialize_key((None::<&RoomId>, alice, "m.push_rules"))?;
	let blob = serialize_key((None::<&RoomId>, alice, count.into_unsigned(), "m.push_rules"))?;
	let named = services.db["roomusertype_roomuserdataid"].get_blocking(&pointer)?;

	assert_eq!(*named, *blob, "the copy is not keyed by the join's count");

	let rules: PushRulesEvent = services
		.account_data
		.get_global(alice, GlobalAccountDataEventType::PushRules)
		.await?;

	let rule = rules.content.global.get(RuleKind::Room, room_id);

	assert!(
		matches!(rule, Some(AnyPushRuleRef::Room(rule)) if !rule.enabled),
		"the join copied the rule with its enabled state"
	);

	Ok(())
}

/// Builds a public v11 room upgraded from `predecessor`: its create event, its
/// creator's join and its join rules, the last two following the first.
///
/// Returns the create and join-rules event IDs, which a later join cites, and
/// the three events for a test to assemble its response from.
fn successor_room(
	services: &Services,
	room_id: &RoomId,
	predecessor: &RoomId,
) -> Result<(OwnedEventId, OwnedEventId, [Value; 3])> {
	let content = json!({
		"room_version": "11",
		"predecessor": { "room_id": predecessor, "event_id": "$tombstone" },
	});

	let [(create_id, create), (join_id, join)] = room_created(services, room_id, &content)?;
	let (rules_id, rules) = public_join_rules(services, room_id, &create_id, &join_id)?;

	Ok((create_id, rules_id, [create, join, rules]))
}

/// A profile change after a local user's remote successor join copies nothing.
///
/// The join copied the rule and the user then dropped it; the profile change
/// replaces that join, so it must not copy the rule back.
#[tokio::test]
async fn a_profile_change_after_a_remote_successor_join_copies_nothing() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room_id = room_id!("!changed:localhost");
	let old = room_id!("!old:localhost");
	let alice = user_id!("@alice:localhost");
	let (create_id, rules_id, response) = successor_room(services, room_id, old)?;
	let state = ingest_response(services, room_id, &[], &response).await?;

	put_disabled_room_rules(services, alice, [old]).await?;

	let alice_join = alice_join(services, room_id, &create_id, &rules_id)?;
	let alice_join_id = alice_join.0.clone();

	complete_join(services, room_id, &state, alice_join).await?;

	assert!(has_room_rule(services, alice, room_id).await?, "the join copied no rule");

	put_disabled_room_rules(services, alice, [old]).await?;

	let change = profile_change(services, room_id, &create_id, &rules_id, &alice_join_id)?;
	let (pdu, event) = federation_pdu(room_id, change)?;
	let state_lock = services.state.mutex.lock(room_id).await;

	append_over_state(services, &pdu, event, &state_lock).await?;
	drop(state_lock);

	assert!(
		!has_room_rule(services, alice, room_id).await?,
		"the profile change copied the rule"
	);

	Ok(())
}

async fn has_room_rule(services: &Services, user_id: &UserId, room_id: &RoomId) -> Result<bool> {
	let rules: PushRulesEvent = services
		.account_data
		.get_global(user_id, GlobalAccountDataEventType::PushRules)
		.await?;

	let present = rules
		.content
		.global
		.get(RuleKind::Room, room_id)
		.is_some();

	Ok(present)
}

/// `@alice:localhost`'s profile change, a join with a display name citing her
/// join `join_id` as its previous event and her membership.
fn profile_change(
	services: &Services,
	room_id: &RoomId,
	create_id: &OwnedEventId,
	rules_id: &OwnedEventId,
	join_id: &OwnedEventId,
) -> Result<(OwnedEventId, Value)> {
	let alice = "@alice:localhost";
	let change = json!({
		"type": "m.room.member",
		"state_key": alice,
		"content": { "membership": "join", "displayname": "Alice" },
		"room_id": room_id,
		"sender": alice,
		"origin_server_ts": 2,
		"depth": 4,
		"prev_events": [join_id],
		"auth_events": [create_id, rules_id, join_id],
	});

	signed(services, &RoomVersionId::V11, change)
}

/// A local user's profile change over a join this server holds only as an
/// outlier copies nothing.
///
/// The response supplies the prior join as state, so the replacement must be
/// recognized without a timeline position.
#[tokio::test]
async fn a_profile_change_over_an_outlier_join_copies_nothing() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room_id = room_id!("!outlier:localhost");
	let old = room_id!("!old:localhost");
	let alice = user_id!("@alice:localhost");
	let (create_id, rules_id, [create, join, rules]) = successor_room(services, room_id, old)?;
	let (alice_join_id, alice_join) = alice_join(services, room_id, &create_id, &rules_id)?;
	let response = [create, join, rules, alice_join];
	let state = ingest_response(services, room_id, &[], &response).await?;

	put_disabled_room_rules(services, alice, [old]).await?;

	let change = profile_change(services, room_id, &create_id, &rules_id, &alice_join_id)?;

	complete_join(services, room_id, &state, change).await?;

	assert!(
		!has_room_rule(services, alice, room_id).await?,
		"the profile change copied the rule"
	);

	Ok(())
}
