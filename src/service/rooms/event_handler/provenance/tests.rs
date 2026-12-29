use std::{fmt::Debug, iter::once, sync::Arc, time::Duration};

use futures::FutureExt;
use ruma::{
	CanonicalJsonObject, EventId, MilliSecondsSinceUnixEpoch, OwnedEventId, RoomId,
	RoomVersionId, ServerName, UInt, api::error::ErrorKind, event_id, events::StateEventType,
	room_id, server_name, user_id,
};
use serde_json::{Value, from_value, json, to_value, to_vec};
use tuwunel_core::{Error, Result, config::Figment, utils::future::within};
use tuwunel_matrix::{PduEvent, room_version::rules as room_version_rules};

use super::{
	super::{
		eval::{Eval, Intake},
		handle_incoming_pdu::Handled,
	},
	check_create_reference, check_local_join_sender,
};
use crate::{
	Services,
	rooms::state_compressor::CompressedStateEvent,
	test_utils::{
		StateEvent, creator_join, fixture, other_create, pdu_json, receive, remote_create,
		remote_key, remote_signed, room, save_room_state, signed_state, state_event,
		store_outlier, timeline_room, with_field, with_state_key,
	},
};

/// A create event must be the room's known create.
///
/// In room version 11 every other event must also name the known create among
/// its auth events.
#[test]
fn a_known_create_is_the_room_anchor() -> Result {
	let id = event_id!("$create");
	let room = room_id!("!room:example.com");
	let alice = user_id!("@alice:example.com");
	let rules = room_version_rules(&RoomVersionId::V11)?;
	let create: PduEvent =
		from_value(with_state_key(pdu_json(id, room, alice, "m.room.create", &json!({})), ""))?;

	check_create_reference(&create, &rules, id)?;
	check_create_reference(&create, &rules, event_id!("$different"))
		.expect_err("different create ID");

	let name = json!({ "name": "Example" });
	let name = pdu_json(event_id!("$name"), room, alice, "m.room.name", &name);
	let name: PduEvent =
		from_value(with_state_key(with_field(name, "auth_events", json!([id])), ""))?;

	check_create_reference(&name, &rules, id)?;
	check_create_reference(&name, &rules, event_id!("$different"))
		.expect_err("different auth anchor");

	Ok(())
}

/// In room version 12 the room ID names the create event, so no other event
/// needs to list it among its auth events.
///
/// The same event without the reference fails the room version 11 check.
#[test]
fn a_v12_event_names_its_create_through_the_room() -> Result {
	let create_id = event_id!("$create");
	let alice = user_id!("@alice:example.com");
	let room_id = room_id!("!room:example.com");
	let name = json!({ "name": "Example" });
	let name = pdu_json(event_id!("$name"), room_id, alice, "m.room.name", &name);
	let name: PduEvent = from_value(with_state_key(name, ""))?;

	check_create_reference(&name, &room_version_rules(&RoomVersionId::V12)?, create_id)?;
	check_create_reference(&name, &room_version_rules(&RoomVersionId::V11)?, create_id)
		.expect_err("room version 11 needs the reference");

	Ok(())
}

/// A local user's join must be sent by that user; other memberships, and joins
/// for another server's users, are left to the room's rules.
///
/// A membership that does not parse fails the check.
#[test]
fn a_local_join_is_self_sent() -> Result {
	let alice = user_id!("@alice:example.com");
	let local = server_name!("example.com");
	let member = |key: &str, membership: Value| -> Result<PduEvent> {
		let content = json!({ "membership": membership });
		let room_id = room_id!("!room:example.com");
		let event = pdu_json(event_id!("$member"), room_id, alice, "m.room.member", &content);

		Ok(from_value(with_state_key(event, key))?)
	};

	check_local_join_sender(&member(alice.as_str(), json!("join"))?, local)?;
	check_local_join_sender(&member("@bob:remote.example", json!("join"))?, local)?;

	for membership in ["invite", "leave", "ban"] {
		check_local_join_sender(&member("@bob:example.com", json!(membership))?, local)?;
	}

	check_local_join_sender(&member("@bob:example.com", json!("join"))?, local)
		.expect_err("different local user");

	check_local_join_sender(&member("@bob:example.com", json!(5))?, local)
		.expect_err("unparsable membership");

	Ok(())
}

/// The known create comes from the room's current state.
///
/// Before the room has state there is none, and a state without a create event
/// gives none. A create event that storage lost is still known by its ID. An
/// unreadable reverse mapping of the create's short ID, or an unreadable state
/// pointer, fails the read.
#[tokio::test]
async fn the_known_create_is_read_from_current_state() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room_id = room_id!("!known:localhost");
	let known_create = async || known_create(services, room_id, &RoomVersionId::V11).await;

	assert_eq!(known_create().await?, None, "no state yet");

	let topic = json!({ "topic": "no create" });
	let (topic_id, topic) = signed_state(services, room_id, "m.room.topic", "", &topic)?;
	let topic = store_outlier(services, &StateEventType::RoomTopic, "", &topic_id, topic).await?;

	save_room_state(services, room_id, Arc::new([topic].into())).await?;

	assert_eq!(known_create().await?, None, "a state without a create");

	let [create_id, _] = existing_room(services, room_id).await?;
	let known = Some(create_id.clone());
	let reverse = services
		.short
		.get_shorteventid(&create_id)
		.await?
		.to_be_bytes();

	assert_eq!(known_create().await?, known);

	services.db["shorteventid_eventid"].insert(&reverse, b"\xff");

	known_create()
		.await
		.expect_err("an unreadable reverse mapping");

	services.db["shorteventid_eventid"].insert(&reverse, create_id.as_bytes());

	assert_eq!(known_create().await?, known, "the mapping restored");

	services.db["eventid_outlierpdu"].remove(&create_id);

	assert_eq!(known_create().await?, known, "the event itself lost");

	services.db["roomid_shortstatehash"].insert(room_id.as_bytes(), b"bad");

	known_create()
		.await
		.expect_err("an unreadable state pointer");

	Ok(())
}

async fn known_create(
	services: &Services,
	room_id: &RoomId,
	version: &RoomVersionId,
) -> Result<Option<OwnedEventId>> {
	services
		.event_handler
		.known_create_id(room_id, &room_version_rules(version)?)
		.await
}

/// A held create event is the known one in every room version whose room ID does
/// not name it, since its stored form verifies again.
///
/// It is the known one too when a join claims another version for the room. Its
/// stripped form does not verify, nor does a create event signed for another
/// room or an event of another type.
#[tokio::test]
async fn a_held_create_is_known_once_it_verifies() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let versions = [
		RoomVersionId::V1,
		RoomVersionId::V2,
		RoomVersionId::V3,
		RoomVersionId::V6,
		RoomVersionId::V10,
		RoomVersionId::V11,
	];

	for version in versions.clone() {
		let room_id = &RoomId::parse(format!("!v{version}:localhost"))?;
		let (create_id, create) = create_event(services, &version, room_id)?;
		let known = known_after_holding(services, &version, room_id, &create_id, &create).await?;

		assert_eq!(known, Some(create_id.clone()), "{version}: the held create");

		for claimed in &versions {
			let known = known_create(services, room_id, claimed).await?;

			assert_eq!(known.as_ref(), Some(&create_id), "{version}: joined as {claimed}");
		}

		let stripped = json!({
			"type": create["type"],
			"state_key": create["state_key"],
			"content": create["content"],
			"sender": create["sender"],
			"room_id": room_id,
		});

		let stripped_id = EventId::parse(format!("$stripped{version}:localhost"))?;
		let known =
			known_after_holding(services, &version, room_id, &stripped_id, &stripped).await?;

		assert_eq!(known, None, "{version}: a stripped create");

		let other = &RoomId::parse(format!("!other{version}:localhost"))?;
		let (foreign_id, foreign) = create_event(services, &version, other)?;
		let known =
			known_after_holding(services, &version, room_id, &foreign_id, &foreign).await?;

		assert_eq!(known, None, "{version}: another room's create");

		let topic = with_field(create, "type", json!("m.room.topic"));
		let (topic_id, topic) = stored(services, &version, from_value(topic)?)?;
		let known = known_after_holding(services, &version, room_id, &topic_id, &topic).await?;

		assert_eq!(known, None, "{version}: an event of another type");
	}

	Ok(())
}

fn create_event(
	services: &Services,
	version: &RoomVersionId,
	room_id: &RoomId,
) -> Result<(OwnedEventId, Value)> {
	let event = json!({
		"type": "m.room.create",
		"state_key": "",
		"content": { "creator": "@bob:localhost", "room_version": version },
		"room_id": room_id,
		"sender": "@bob:localhost",
		"origin": "localhost",
		"origin_server_ts": 1,
		"depth": 1,
		"prev_events": [],
		"auth_events": [],
	});

	stored(services, version, from_value(event)?)
}

/// Signs an event and gives it its ID, as this server stores its own.
///
/// Room versions 1 and 2 sign the ID with the event, so it goes in first.
fn stored(
	services: &Services,
	version: &RoomVersionId,
	mut event: CanonicalJsonObject,
) -> Result<(OwnedEventId, Value)> {
	let event_id = services
		.server_keys
		.gen_id_hash_and_sign_event(&mut event, version)?;

	Ok((event_id, to_value(event)?))
}

async fn known_after_holding(
	services: &Services,
	version: &RoomVersionId,
	room_id: &RoomId,
	event_id: &OwnedEventId,
	event: &Value,
) -> Result<Option<OwnedEventId>> {
	let create =
		store(services, &StateEventType::RoomCreate, "", event_id, event.clone()).await?;

	save_room_state(services, room_id, Arc::new([create].into())).await?;

	known_create(services, room_id, version).await
}

/// In room version 12 the known create is the one the room ID names.
///
/// It is known before this server holds any state of the room, and another
/// create event in that state does not change it.
#[tokio::test]
async fn a_v12_room_id_names_the_known_create() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let version = RoomVersionId::V12;
	let room_id = room_id!("!31hneApxJ_1o-63DmFrpeqnkFfWppnzWso1JvH3ogLM");
	let named = event_id!("$31hneApxJ_1o-63DmFrpeqnkFfWppnzWso1JvH3ogLM").to_owned();

	assert_eq!(known_create(services, room_id, &version).await?, Some(named.clone()));

	let (held_id, held) = create_event(services, &version, room_id)?;
	let known = known_after_holding(services, &version, room_id, &held_id, &held).await?;

	assert_eq!(known, Some(named), "a held create does not matter");

	Ok(())
}

/// An event admitted as an outlier to a room this server holds must name the
/// room's create event.
///
/// Another create event for the room is refused before it is stored. An event
/// whose auth events name a previously stored alternate create is refused too,
/// whether admitted directly or pushed, and so is an event naming no create.
#[tokio::test]
async fn an_outlier_must_name_the_known_create() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room_id = room_id!("!anchored:localhost");
	let local = server_name!("localhost");
	let [create_id, join_id] = existing_room(services, room_id).await?;
	let (other_id, other) = other_create(services, room_id)?;
	let (named_id, named) = state_event(services, room_id, StateEvent {
		kind: "m.room.name",
		state_key: "",
		content: &json!({ "name": "anchored" }),
		auth_events: &[&create_id, &join_id],
	})?;

	let misnamed = state_event(services, room_id, StateEvent {
		kind: "m.room.name",
		state_key: "",
		content: &json!({ "name": "other" }),
		auth_events: &[&other_id, &join_id],
	})?;

	let unnamed = state_event(services, room_id, StateEvent {
		kind: "m.room.topic",
		state_key: "",
		content: &json!({ "topic": "unnamed" }),
		auth_events: &[&join_id],
	})?;

	admit(services, local, room_id, &create_id, &named_id, named).await?;

	assert!(services.timeline.pdu_exists(&named_id).await);

	let another = admit(services, local, room_id, &create_id, &other_id, other.clone()).await;

	assert_forbidden(&another);
	assert!(!services.timeline.pdu_exists(&other_id).await, "another create is not stored");

	store(services, &StateEventType::RoomCreate, "", &other_id, other).await?;

	assert_forbidden(&receive(services, local, room_id, misnamed.clone()).await);

	for (event_id, event) in [misnamed, unnamed] {
		assert_forbidden(&admit(services, local, room_id, &create_id, &event_id, event).await);
		assert!(!services.timeline.pdu_exists(&event_id).await, "{event_id} is not stored");
	}

	Ok(())
}

/// A pushed event is not admitted when the stored create event's ID differs
/// from the ID in the room's state.
///
/// That ID anchors provenance, so the mismatch fails as a storage error rather
/// than checking events against the stored copy's own ID.
#[tokio::test]
async fn a_create_naming_another_id_fails_admission() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room_id = room_id!("!misfiled:localhost");
	let local = server_name!("localhost");
	let [(create_id, create), (join_id, join)] = room(services, room_id)?;
	let (other_id, _) = other_create(services, room_id)?;
	let misfiled = with_field(create, "event_id", json!(other_id));
	let create = store_outlier(services, &StateEventType::RoomCreate, "", &create_id, misfiled);
	let create = create.await?;
	let join =
		store(services, &StateEventType::RoomMember, "@bob:localhost", &join_id, join).await?;

	save_room_state(services, room_id, Arc::new([create, join].into())).await?;

	let name = state_event(services, room_id, StateEvent {
		kind: "m.room.name",
		state_key: "",
		content: &json!({ "name": "misfiled" }),
		auth_events: &[&create_id, &join_id],
	})?;

	let name_id = name.0.clone();
	let received = receive(services, local, room_id, name).await;

	assert!(matches!(received, Err(Error::Database(_))), "{received:?}");
	assert!(!services.timeline.pdu_exists(&name_id).await, "the event is not stored");

	Ok(())
}

/// A stored outlier is not promoted to the timeline when it names another
/// create than the room's, or when it is a local user's join another user sent.
///
/// Each outlier stands for a copy stored before the checks existed: a name
/// citing a stored alternate create, and mallory's join for bob.
#[tokio::test]
async fn an_outlier_failing_provenance_is_not_promoted() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room_id = room_id!("!promoted:localhost");
	let remote = server_name!("remote.example");
	let key = remote_key(services, remote)?;
	let [create_id, join_id] = existing_room(services, room_id).await?;
	let (other_id, other) = other_create(services, room_id)?;
	let (name_id, name) = state_event(services, room_id, StateEvent {
		kind: "m.room.name",
		state_key: "",
		content: &json!({ "name": "other" }),
		auth_events: &[&other_id, &join_id],
	})?;

	let forged = creator_join(room_id, "@bob:localhost", &create_id);
	let (forged_id, forged) = remote_signed(remote, &key, &RoomVersionId::V11, forged)?;

	store(services, &StateEventType::RoomCreate, "", &other_id, other).await?;
	store(services, &StateEventType::RoomName, "", &name_id, name.clone()).await?;

	let member = StateEventType::RoomMember;

	store(services, &member, "@bob:localhost", &forged_id, forged.clone()).await?;

	for (event_id, event) in [(name_id, name), (forged_id, forged)] {
		assert_forbidden(&promote(services, room_id, &create_id, &event_id, event).await);
		assert!(
			services
				.timeline
				.get_pdu_id(&event_id)
				.await
				.is_err(),
			"{event_id} stays an outlier"
		);
	}

	Ok(())
}

/// A remote user's join for this server's room creator is refused when pushed.
///
/// Bob created his room here and left it, and he stays left, where an admitted
/// forged join would rejoin him. The same join for the remote server's own
/// creator enters the timeline and joins that creator. Each join follows only
/// its room's create event, which the room version's rules allow before they
/// check that a join is self-sent.
#[tokio::test]
async fn a_forged_creator_join_is_refused_only_for_a_local_creator() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let remote = server_name!("remote.example");
	let key = remote_key(services, remote)?;
	let version = RoomVersionId::V11;
	let bob = user_id!("@bob:localhost");
	let local_room = room_id!("!local:localhost");
	let [(local_create, create), join] = room(services, local_room)?;
	let leave = state_event(services, local_room, StateEvent {
		kind: "m.room.member",
		state_key: bob.as_str(),
		content: &json!({ "membership": "leave" }),
		auth_events: &[&local_create, &join.0],
	})?;

	timeline_room(services, local_room, [(local_create.clone(), create), join, leave]).await?;

	assert!(
		services
			.state_cache
			.is_left(bob, local_room)
			.await
	);

	let forged = creator_join(local_room, bob.as_str(), &local_create);
	let forged = remote_signed(remote, &key, &version, forged)?;
	let forged_id = forged.0.clone();

	assert_forbidden(&receive(services, remote, local_room, forged).await);
	assert!(!services.timeline.pdu_exists(&forged_id).await, "the forged join is not stored");
	assert!(
		services
			.state_cache
			.is_left(bob, local_room)
			.await,
		"bob is still left"
	);

	let remote_bob = user_id!("@bob:remote.example");
	let remote_room = room_id!("!remote:remote.example");
	let create = remote_create(remote_room, remote_bob);
	let create = remote_signed(remote, &key, &version, create)?;
	let create_id = create.0.clone();

	timeline_room(services, remote_room, [create]).await?;

	let join = creator_join(remote_room, remote_bob.as_str(), &create_id);
	let join = remote_signed(remote, &key, &version, join)?;
	let join_id = join.0.clone();

	receive(services, remote, remote_room, join).await?;

	let appended = services.timeline.get_pdu_id(&join_id).await;
	let joined = services
		.state_cache
		.is_joined(remote_bob, remote_room)
		.await;

	assert!(appended.is_ok(), "the remote creator's join enters the timeline");
	assert!(joined, "the remote creator joins");

	Ok(())
}

/// Stores a v11 room's create event and its creator's join as outliers, and
/// makes the two the room's current state.
///
/// The create event's ID comes first and the join's second.
async fn existing_room(services: &Services, room_id: &RoomId) -> Result<[OwnedEventId; 2]> {
	let [(create_id, create), (join_id, join)] = room(services, room_id)?;
	let create = store(services, &StateEventType::RoomCreate, "", &create_id, create).await?;
	let join =
		store(services, &StateEventType::RoomMember, "@bob:localhost", &join_id, join).await?;

	save_room_state(services, room_id, Arc::new([create, join].into())).await?;

	Ok([create_id, join_id])
}

/// Stores an event as an outlier with its event ID, and compresses its state
/// entry.
///
/// Auth-event reads expect the ID in the stored JSON.
async fn store(
	services: &Services,
	kind: &StateEventType,
	state_key: &str,
	event_id: &OwnedEventId,
	event: Value,
) -> Result<CompressedStateEvent> {
	let event = with_field(event, "event_id", json!(event_id));

	store_outlier(services, kind, state_key, event_id, event).await
}

/// Admits an event as an outlier of a v11 room against the room's create event.
///
/// Its auth events must already be held, since none are fetched.
async fn admit(
	services: &Services,
	origin: &ServerName,
	room_id: &RoomId,
	create_id: &EventId,
	event_id: &EventId,
	event: Value,
) -> Result<(PduEvent, CanonicalJsonObject)> {
	let eval = Eval {
		origin,
		room_id,
		event_id,
		room_version: &RoomVersionId::V11,
		create_event_id: create_id,
		recursion_level: 0,
		auth_events_known: true,
	};

	services
		.event_handler
		.handle_outlier_pdu(eval, from_value(event)?)
		.await
}

/// Promotes a stored outlier of a v11 room against the room's create event.
///
/// Past the checks, promotion fetches state for the outlier and waits on the
/// network, so the call is bounded.
async fn promote(
	services: &Services,
	room_id: &RoomId,
	create_id: &EventId,
	event_id: &EventId,
	event: Value,
) -> Result<Handled> {
	let pdu: PduEvent = from_value(with_field(event.clone(), "event_id", json!(event_id)))?;
	let eval = Eval {
		origin: server_name!("localhost"),
		room_id,
		event_id,
		room_version: &RoomVersionId::V11,
		create_event_id: create_id,
		recursion_level: 0,
		auth_events_known: true,
	};

	let promotion = services
		.event_handler
		.upgrade_outlier_to_timeline_pdu(eval, pdu, from_value(event)?, Intake::Pushed)
		.boxed(); // size firewall

	within(Duration::from_secs(10), promotion, "promotion did not stop at the checks").await?
}

#[track_caller]
fn assert_forbidden<T: Debug>(result: &Result<T>) {
	assert!(
		result
			.as_ref()
			.is_err_and(|error| matches!(error.kind(), ErrorKind::Forbidden)),
		"{result:?}"
	);
}

#[tokio::test]
async fn signed_outlier_size_survives_promotion() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!size:localhost");
	let ids = existing_room(services, room).await?;
	let local = server_name!("localhost");
	let (id, event) = sized_state(services, room, &ids, 65_536)?;
	let (_, stored) = admit(services, local, room, &ids[0], &id, event).await?;

	assert_eq!(stored["event_id"].as_str(), Some(id.as_str()));
	assert!(services.timeline.pdu_exists(&id).await);

	let restored = with_field(to_value(stored)?, "unsigned", json!({"age": 1}));

	assert_forbidden(&promote(services, room, event_id!("$wrong"), &id, restored).await);

	let (id, event) = sized_state(services, room, &ids, 65_537)?;
	let result = admit(services, local, room, &ids[0], &id, event).await;

	assert_eq!(result.unwrap_err().kind(), ErrorKind::TooLarge);
	assert!(!services.timeline.pdu_exists(&id).await);
	Ok(())
}

/// An oversized outlier stored by an earlier release is not reused as a
/// previous event.
///
/// The limit is on the event's federation form, so one of exactly 65,536 bytes
/// passes though its stored form also holds the event ID.
#[tokio::test]
#[tracing::instrument(level = "debug")]
async fn a_stored_outlier_over_the_limit_is_not_reused() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!stored-size:localhost");
	let ids = existing_room(services, room).await?;
	let (fit_id, fit) = sized_state(services, room, &ids, 65_536)?;
	let (big_id, big) = sized_state(services, room, &ids, 65_537)?;

	store(services, &StateEventType::RoomName, "", &fit_id, fit).await?;
	store(services, &StateEventType::RoomName, "", &big_id, big).await?;

	let eval = Eval {
		origin: server_name!("localhost"),
		room_id: room,
		event_id: event_id!("$incoming"),
		room_version: &RoomVersionId::V11,
		create_event_id: &ids[0],
		recursion_level: 0,
		auth_events_known: true,
	};

	// Later than both events, so their own prev events are not walked.
	let cutoff = MilliSecondsSinceUnixEpoch(UInt::MAX);
	let held = [&*fit_id, &*big_id].into_iter();
	let fetched = services
		.event_handler
		.fetch_prev(eval, cutoff, held)
		.boxed() // size firewall
		.await?;

	assert!(fetched.pdus.contains_key(&fit_id), "an event at the limit was dropped");
	assert!(!fetched.pdus.contains_key(&big_id), "an event over the limit was reused");

	Ok(())
}

fn sized_state(
	services: &Services,
	room_id: &RoomId,
	ids: &[OwnedEventId; 2],
	len: usize,
) -> Result<(OwnedEventId, Value)> {
	let build = |pad| {
		let state = StateEvent {
			kind: "m.room.name",
			state_key: "",
			content: &Value::Object(
				once(("name".into(), Value::String("a".repeat(pad)))).collect(),
			),
			auth_events: &[&ids[0], &ids[1]],
		};

		state_event(services, room_id, state)
	};

	let empty = to_vec(&build(0)?.1)?.len();
	let event = build(len.checked_sub(empty).unwrap())?;

	assert_eq!(to_vec(&event.1)?.len(), len);
	Ok(event)
}

#[tokio::test]
async fn received_size_precedes_discard() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!discard:localhost");
	let ids = existing_room(services, room).await?;
	let (id, event) = sized_state(services, room, &ids, 65_536)?;
	let name = event["content"]["name"].as_str().unwrap();
	let altered = with_field(event.clone(), "content", json!({"name": format!("{name}x")}));
	let unsigned = with_field(event, "unsigned", json!({"age": 1}));

	for oversized in [altered, unsigned] {
		assert!(to_vec(&oversized)?.len() > 65_536);

		let result =
			admit(services, server_name!("localhost"), room, &ids[0], &id, oversized).await;

		assert_eq!(result.unwrap_err().kind(), ErrorKind::TooLarge);
	}

	Ok(())
}
