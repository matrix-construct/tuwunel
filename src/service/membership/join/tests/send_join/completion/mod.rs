//! A remote join completed against the state its send_join response admitted.

mod versions;

use std::{iter::once, sync::Arc};

use futures::FutureExt;
use ruma::{
	CanonicalJsonObject, EventId, OwnedEventId, RoomId, RoomVersionId, ServerName, UserId,
	events::{
		GlobalAccountDataEventType, RoomAccountDataEventType, StateEventType,
		push_rules::PushRulesEvent,
	},
	push::{AnyPushRuleRef, RuleKind},
	room_id, server_name, user_id,
};
use serde_json::{Value, json, to_value};
use tuwunel_core::{Result, config::Figment};
use tuwunel_database::{keyval::KeyBuf, serialize_key};
use tuwunel_matrix::{EventTypeExt, PduEvent, room::state::resolution::StateMap};

use super::{complete_join, federation_pdu, ingest_response};
use crate::{
	Services,
	rooms::{
		short::ShortStateHash, state::event_row::State as EventState, timeline::RoomMutexGuard,
	},
	test_utils::{
		Moves, Oldest, StateEvent, aggregate_count, alice_join, bob, creator_join, direct,
		event_state, fixture, full_state, handle_map, held_through_write, joined_position,
		member_event, one_write, public_room, public_room_created, put_disabled_room_rules,
		put_power_rule, put_predecessor_data, remote_key, remote_signed, signed, state_event,
		state_pointer, timeline_room, with_field,
	},
};

type State = StateMap<OwnedEventId>;

/// A signed event beside its ID.
type Event = (OwnedEventId, Value);

const PLACED: &str = "eventid_pduid";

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
	let [(create_id, create), (join_id, join), (rules_id, rules)] =
		public_room(services, room_id)?;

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

/// A local user's first remote join, into a room with no state here, commits
/// the response's state, its membership replay and the join in one write.
///
/// The join's association names the response's state, and the room's state is
/// that state with the join added. The response's members, one of them remote,
/// are joined beside alice, she at her join's count, and both servers' rows are
/// written each way.
#[tokio::test]
async fn a_first_remote_join_commits_its_replay_and_state_in_its_write() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room_id = room_id!("!first:localhost");
	let alice = user_id!("@alice:localhost");
	let (state, alice_join) = first_join(services, room_id).await?;
	let alice_join_id = alice_join.0.clone();
	let remote = remote();
	let shorteventid = services
		.short
		.get_or_create_shorteventid(&alice_join_id)
		.await?;

	let local = services.globals.server_name();
	let room_key = || KeyBuf::from_slice(room_id.as_bytes());
	let rows = [
		("eventid_pduid", KeyBuf::from_slice(alice_join_id.as_bytes())),
		("shorteventid_shortstatehash", KeyBuf::from_slice(&shorteventid.to_be_bytes())),
		("roomid_shortstatehash", room_key()),
		("roomuserid_joined", serialize_key((room_id, bob()))?),
		("roomuserid_joined", serialize_key((room_id, carol()))?),
		("roomuserid_joined", serialize_key((room_id, alice))?),
		("roomserverids", serialize_key((room_id, local))?),
		("roomserverids", serialize_key((room_id, remote))?),
		("serverroomids", serialize_key((local, room_id))?),
		("serverroomids", serialize_key((remote, room_id))?),
		("roomid_joinedcount", room_key()),
	];

	let watched = rows.clone();
	let join = complete_join(services, room_id, &state, alice_join).boxed(); // size firewall
	let seen = one_write(services, &rows, join, move |services| {
		watched
			.iter()
			.all(|(map, key)| services.db[*map].get_blocking(key).is_ok())
			&& aggregate_count(services, "roomid_joinedcount", room_id) == Some(3)
	})
	.await?;

	assert_eq!(seen, [Some(true); 11], "a row of the join's write outside it");

	assert_joined_over(services, room_id, state, alice, &alice_join_id).await
}

/// Ingests a public room's send_join response naming its creator and carol of
/// `remote.example` joined, and returns its state and alice's join.
async fn first_join(services: &Services, room_id: &RoomId) -> Result<(State, Event)> {
	let remote = remote();
	let key = remote_key(services, remote)?;
	let [(create_id, create), (_, join), (rules_id, rules)] = public_room(services, room_id)?;
	let carol_join = member_event(room_id, carol(), "join", &create_id, &rules_id);
	let (_, carol_join) = remote_signed(remote, &key, &RoomVersionId::V11, carol_join)?;
	let response = [create, join, rules, carol_join];
	let state = ingest_response(services, room_id, &[], &response).await?;
	let alice_join = alice_join(services, room_id, &create_id, &rules_id)?;

	Ok((state, alice_join))
}

/// Checks that `user_id`'s join `join_id` went in over the response's `state`.
///
/// The join's state before it is `state`, the room's state is `state` with the
/// join, and the user is joined at the join's count.
async fn assert_joined_over(
	services: &Services,
	room_id: &RoomId,
	state: State,
	user_id: &UserId,
	join_id: &EventId,
) -> Result {
	let before = services.state.pdu_shortstatehash(join_id).await?;
	let before = full_state(services, before).await?;

	assert_eq!(before, state, "the join's state before it is the response's");

	let member_key = StateEventType::RoomMember.with_state_key(user_id.as_str());
	let after = services
		.state
		.get_room_shortstatehash(room_id)
		.await?;

	let after = full_state(services, after).await?;
	let joined: State = state
		.into_iter()
		.chain(once((member_key, join_id.to_owned())))
		.collect();

	assert_eq!(after, joined, "the room's state is the response's with the join");

	let position = services
		.state_cache
		.get_joined_count(room_id, user_id)
		.await?;

	let count = services.timeline.get_pdu_count(join_id).await?;

	assert_eq!(position, count.into_unsigned(), "{user_id} is joined at the join's count");

	Ok(())
}

fn carol() -> &'static UserId { user_id!("@carol:remote.example") }

fn remote() -> &'static ServerName { server_name!("remote.example") }

/// A remote rejoin installs the response's state, not the state held here.
///
/// This server holds alice's and dave's leaves, under power levels that leave
/// her without the power to notify the room. The response names her invited,
/// gives her that power, and names dave and carol joined. Her join replaces
/// the invite, and dave, joined again only through the replay, is highlighted
/// by his rule for a sender with that power.
#[tokio::test]
async fn a_remote_rejoin_derives_its_state_from_the_response_not_the_pointer() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room_id = room_id!("!rejoin:localhost");
	let (alice, dave) = (user_id!("@alice:localhost"), user_id!("@dave:localhost"));
	let version = RoomVersionId::V11;
	let (remote, bob) = (remote(), bob());
	let key = remote_key(services, remote)?;
	let [create, join, rules] = public_room(services, room_id)?;
	let power = |users: Value| {
		state_event(services, room_id, StateEvent {
			kind: "m.room.power_levels",
			state_key: "",
			content: &json!({ "users": users }),
			auth_events: &[&create.0, &join.0],
		})
	};

	let unpowered = power(json!({ "@bob:localhost": 100 }))?;
	let powered = power(json!({ "@bob:localhost": 100, "@alice:localhost": 50 }))?;
	let invite = state_event(services, room_id, StateEvent {
		kind: "m.room.member",
		state_key: alice.as_str(),
		content: &json!({ "membership": "invite" }),
		auth_events: &[&create.0, &join.0, &powered.0],
	})?;

	let member =
		|user_id, membership| member_event(room_id, user_id, membership, &create.0, &rules.0);

	let leave = signed(services, &version, member(alice, "leave"))?;
	let dave_leave = signed(services, &version, member(dave, "leave"))?;
	let dave_join = signed(services, &version, member(dave, "join"))?;
	let carol_join = remote_signed(remote, &key, &version, member(carol(), "join"))?;
	let (alice_join_id, alice_join) = alice_join(services, room_id, &create.0, &rules.0)?;
	let invite_id = invite.0.clone();
	let held = [create.clone(), join.clone(), rules.clone(), unpowered, leave, dave_leave];
	let response = [create, join, rules, powered, invite, dave_join, carol_join];

	timeline_room(services, room_id, held).await?;
	services
		.users
		.create(dave, Some("password"), None)
		.await?;

	put_power_rule(services, dave).await?;

	let response = response.map(|(_, event)| event);
	let state = ingest_response(services, room_id, &[], &response).await?;

	joined_states(services, room_id, &state, (alice_join_id.clone(), alice_join)).await?;
	assert_joined_over(services, room_id, state, alice, &alice_join_id).await?;

	let stored = services
		.timeline
		.get_pdu_json(&alice_join_id)
		.await?;

	let unsigned = to_value(&stored)?["unsigned"].clone();

	assert_eq!(unsigned["replaces_state"], invite_id.as_str(), "her join replaces the invite");
	assert_eq!(unsigned["prev_content"]["membership"], "invite", "and names its content");
	assert_eq!(unsigned["prev_sender"], bob.as_str(), "and its sender, the creator");

	for user_id in [bob, dave, carol()] {
		let joined = services
			.state_cache
			.is_joined(user_id, room_id)
			.await;

		assert!(joined, "{user_id} is joined");
	}

	let invited = services
		.state_cache
		.is_invited(alice, room_id)
		.await;

	assert!(!invited, "her invite is recorded");
	assert_eq!(aggregate_count(services, "roomid_joinedcount", room_id), Some(4));

	let listed = services
		.state_cache
		.server_in_room(remote, room_id)
		.await;

	assert!(listed, "carol's server does not list the room");

	let highlights = services
		.pusher
		.highlight_count(dave, room_id)
		.await;

	assert_eq!(highlights, 1, "dave's rule did not highlight her join once");

	Ok(())
}

/// Completes a remote join and returns the states its row records, read as its
/// write first notifies.
///
/// One probe watches the join's place in the timeline and one every state
/// version. Both must find the join placed, with each state its row names stored,
/// so neither state was written ahead of the join.
async fn joined_states(
	services: &Arc<Services>,
	room_id: &RoomId,
	state: &State,
	join: Event,
) -> Result<EventState> {
	let join_id = join.0.clone();
	let shorteventid = services
		.short
		.get_or_create_shorteventid(&join_id)
		.await?;

	let rows = [(PLACED, KeyBuf::from_slice(join_id.as_bytes())), (handle_map(), KeyBuf::new())];
	let join = complete_join(services, room_id, state, join).boxed(); // size firewall
	let seen = one_write(services, &rows, join, move |services| {
		let placed = services.db[PLACED].exists_blocking(join_id.as_bytes());
		let row = event_state(services, shorteventid);
		let stored = |handle: ShortStateHash| {
			services.db[handle_map()]
				.exists_blocking(&handle.to_be_bytes())
				.is_ok()
		};

		let whole = placed.is_ok()
			&& row.is_some_and(|row| stored(row.before) && row.after.is_none_or(stored));

		(whole, row)
	})
	.await?;

	let (whole, row) = seen[0].expect("the join's write never notified");

	assert!(whole, "the join's write lacks a state its row names: {row:?}");
	assert_eq!(seen[1], seen[0], "a state version outside the join's write");

	let row = row.expect("the join has no row");

	Ok(row)
}

/// A joiner the response names invited or joined takes one membership
/// transition, at her join's count.
///
/// Three rooms share a template, their responses naming alice invited by the
/// creator, alice joined earlier, or a topic in her place. Her joins of the
/// three take as many counts, so the replay took none for her own cell; in the
/// first she is joined at her join's count, with no invite recorded.
#[tokio::test]
async fn a_joiner_the_response_names_takes_one_transition_in_her_write() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let alice = user_id!("@alice:localhost");
	let (invited, joined) = (room_id!("!invited:localhost"), room_id!("!joined:localhost"));
	let control = room_id!("!control:localhost");
	let (invite, topic) = (json!({ "membership": "invite" }), json!({ "topic": "control" }));

	// Ahead of every join, so none takes a count for a state key.
	for (event_type, state_key) in [
		(StateEventType::RoomCreate, ""),
		(StateEventType::RoomJoinRules, ""),
		(StateEventType::RoomTopic, ""),
		(StateEventType::RoomMember, bob().as_str()),
		(StateEventType::RoomMember, alice.as_str()),
	] {
		services
			.short
			.get_or_create_shortstatekey(&event_type, state_key)
			.await?;
	}

	let invite_of = |[create, join, _]: &[Event; 3]| {
		state_event(services, invited, StateEvent {
			kind: "m.room.member",
			state_key: alice.as_str(),
			content: &invite,
			auth_events: &[&create.0, &join.0],
		})
	};

	let earlier_join = |[create, _, rules]: &[Event; 3]| {
		let earlier = member_event(joined, alice, "join", &create.0, &rules.0);
		let content = json!({ "membership": "join", "displayname": "earlier" });

		signed(services, &RoomVersionId::V11, with_field(earlier, "content", content))
	};

	let topic_of = |[create, join, _]: &[Event; 3]| {
		state_event(services, control, StateEvent {
			kind: "m.room.topic",
			state_key: "",
			content: &topic,
			auth_events: &[&create.0, &join.0],
		})
	};

	let (state, join_id, taken) = counted_join(services, invited, invite_of).await?;
	let (joined_state, _, joined_taken) = counted_join(services, joined, earlier_join).await?;
	let (control_state, _, control_taken) = counted_join(services, control, topic_of).await?;

	let sizes = [state.len(), joined_state.len(), control_state.len()];

	assert_eq!(sizes, [4; 3], "a response's fourth event was not admitted");
	assert_eq!([taken, joined_taken], [control_taken; 2], "a join took another count");
	assert_joined_over(services, invited, state, alice, &join_id).await?;

	let invite_held = services
		.state_cache
		.is_invited(alice, invited)
		.await;

	assert!(!invite_held, "her invite is recorded");

	Ok(())
}

/// Ingests a public room's response naming its creator joined and one more
/// state event, which `stated` builds from the room's first three, then
/// completes alice's join.
///
/// The counts are taken across the join alone, so building and ingesting the
/// response cannot change the comparison. Returns the response's state, the
/// join's ID and that number of counts.
async fn counted_join<Stated>(
	services: &Services,
	room_id: &RoomId,
	stated: Stated,
) -> Result<(State, OwnedEventId, u64)>
where
	Stated: FnOnce(&[Event; 3]) -> Result<Event>,
{
	let room = public_room(services, room_id)?;
	let (_, stated) = stated(&room)?;
	let [(create_id, create), (_, join), (rules_id, rules)] = room;
	let state = ingest_response(services, room_id, &[], &[create, join, rules, stated]).await?;
	let alice_join = alice_join(services, room_id, &create_id, &rules_id)?;
	let alice_join_id = alice_join.0.clone();
	let start = services.globals.pending_count().end;

	complete_join(services, room_id, &state, alice_join).await?;

	let taken = services
		.globals
		.pending_count()
		.end
		.saturating_sub(start);

	Ok((state, alice_join_id, taken))
}

/// The count of the response's state stays unretired until a remote join's write
/// commits.
///
/// It is the oldest the join takes: the room's state with the join and the
/// response's replayed members take later ones. Readers following the retired
/// frontier then cannot reach any of these rows before the write commits.
#[tokio::test]
async fn a_remote_joins_oldest_count_is_held_until_its_write() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room_id = room_id!("!held:localhost");
	let (state, alice_join) = first_join(services, room_id).await?;

	assert_eq!(joined_position(services, room_id, bob()), None, "joined before the write");

	let shorteventid = services
		.short
		.get_or_create_shorteventid(&alice_join.0)
		.await?;

	let moves = Moves {
		room_id,
		oldest: Oldest::Before(shorteventid),
		joined: Some(bob()),
	};

	let join = complete_join(services, room_id, &state, alice_join).boxed(); // size firewall
	let position = held_through_write(services, moves, join).await?;
	let pointer = state_pointer(services, room_id);

	assert!(pointer > Some(position), "the state with the join is older than the response's");
	assert!(
		joined_position(services, room_id, bob()) > pointer,
		"the replay is older than both"
	);

	Ok(())
}

/// A remote join queues its room once for its withheld sticky events to be
/// weighed again, since it replaces the room's state.
///
/// The fixture runs no workers, so the queue still holds every room the join
/// queued.
#[tokio::test]
async fn a_remote_join_queues_its_room_for_the_sticky_reweigh() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room_id = room_id!("!reweighed:localhost");
	let (state, alice_join) = first_join(services, room_id).await?;

	assert_eq!(services.sticky.take_queued().count(), 0, "a room queued before the join");

	complete_join(services, room_id, &state, alice_join).await?;

	let queued: Vec<_> = services.sticky.take_queued().collect();

	assert_eq!(queued, [room_id.to_owned()], "the join queued its room once");

	Ok(())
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

/// A remote successor join copies the user's tags, `m.direct` entry and
/// disabled room push rule from the predecessor.
///
/// Each copy is keyed by the join's count, and the rule stays disabled. The
/// room has no state here before the join, so the copies read the predecessor
/// from the response's state the join carries into its write.
#[tokio::test]
async fn a_remote_successor_join_copies_from_its_predecessor() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room_id = room_id!("!successor:localhost");
	let old = room_id!("!old:localhost");
	let alice = user_id!("@alice:localhost");
	let (create_id, rules_id, response) = successor_room(services, room_id, old)?;
	let state = ingest_response(services, room_id, &[], &response).await?;

	put_predecessor_data(services, old, alice).await?;

	let alice_join = alice_join(services, room_id, &create_id, &rules_id)?;
	let join_id = alice_join.0.clone();

	complete_join(services, room_id, &state, alice_join).await?;

	let count = services
		.timeline
		.get_pdu_count(&join_id)
		.await?
		.into_unsigned();

	for (room, kind) in [(Some(room_id), "m.tag"), (None, "m.direct"), (None, "m.push_rules")] {
		let copied = written_at(services, room, kind, alice, count)?;

		assert!(copied, "{kind}: the copy is not keyed by the join's count");
	}

	let tags: Value = services
		.account_data
		.get_room(room_id, alice, RoomAccountDataEventType::Tag)
		.await?;

	let listing = direct(services, alice).await?;

	assert_eq!(tags["content"], json!({ "tags": { "u.work": {} } }), "the tags copied");
	assert_eq!(listing["@bob:localhost"], json!([old, room_id]), "listed beside it");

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

/// Reads whether `user_id`'s account data of `kind`, in `room_id` or global
/// with `None`, was last written at `count`.
///
/// The data's pointer must name the row keyed by `count`: a row written at an
/// older count may still be stored beside it.
fn written_at(
	services: &Services,
	room_id: Option<&RoomId>,
	kind: &str,
	user_id: &UserId,
	count: u64,
) -> Result<bool> {
	let pointer = serialize_key((room_id, user_id, kind))?;
	let blob = serialize_key((room_id, user_id, count, kind))?;
	let named = services.db["roomusertype_roomuserdataid"].get_blocking(&pointer)?;

	Ok(*named == *blob)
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

	let [(create_id, create), (_, join), (rules_id, rules)] =
		public_room_created(services, room_id, &content)?;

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
) -> Result<Event> {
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

/// A local user's join over a join of hers that only the response names is a
/// first join here.
///
/// This server never recorded the earlier join, so her tags and `m.direct`
/// entry copy from the predecessor at the new join's count, where she is
/// joined. The new join replaces her join in the response's state, without a
/// timeline position, so her room push rule is not copied.
#[tokio::test]
async fn a_joiner_the_response_names_joined_is_a_first_join_here() -> Result {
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

	put_predecessor_data(services, old, alice).await?;

	let change = profile_change(services, room_id, &create_id, &rules_id, &alice_join_id)?;
	let change_id = change.0.clone();

	complete_join(services, room_id, &state, change).await?;

	let count = services
		.timeline
		.get_pdu_count(&change_id)
		.await?
		.into_unsigned();

	for (room, kind) in [(Some(room_id), "m.tag"), (None, "m.direct")] {
		let copied = written_at(services, room, kind, alice, count)?;

		assert!(copied, "{kind}: the copy is not keyed by the join's count");
	}

	assert!(!has_room_rule(services, alice, room_id).await?, "the join copied the rule");
	assert_eq!(
		joined_position(services, room_id, alice),
		Some(count),
		"joined at another count"
	);

	Ok(())
}
