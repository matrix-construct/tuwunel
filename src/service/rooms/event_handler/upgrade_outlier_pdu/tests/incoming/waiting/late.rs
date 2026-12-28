//! A redaction that backfill brings after its event was placed applies to it at
//! once.
//!
//! The write that places the redaction rewrites the event, as an append of the
//! redaction would, when its sender may redact it.

use futures::FutureExt;
use ruma::{EventId, RoomId, RoomVersionId, events::room::member::MembershipState, room_id};
use serde_json::{Value as JsonValue, json, to_value, value::to_raw_value};
use tokio::time::{Duration, timeout};
use tuwunel_core::{Result, config::Figment};
use tuwunel_database::Cbor;
use tuwunel_matrix::pdu::PduCount;

use super::{
	super::{
		SignedEvent, backfill, bob, carol, member, message,
		pending::{erin, redacted_by, signed_opening},
		redaction, remote,
		replaced::hold,
		stored,
	},
	Early, early, pending, placed, soft_failed,
	weighed::policy,
};
use crate::{
	Services,
	rooms::timeline::Backfilled,
	test_utils::{
		alice, fixture, readable, receive, released_after, set_membership, signed, timeline_room,
		with_field,
	},
};

/// Bob's redaction, fetched after the message it names came live, strips the
/// message.
///
/// The message's original is kept, Alice gets back the count it raised, and the
/// room's cached summary goes, as after a redaction received live. The redaction
/// itself takes its place in history, with nothing left waiting.
#[tokio::test]
async fn a_fetched_redaction_strips_a_live_message() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!late:remote.example");
	let (sign, [create, creator_join, public]) = signed_opening(services, room)?;

	services
		.users
		.create(alice(), Some("password"), None)
		.await?;

	let creator_auth = [&create.0, &creator_join.0];
	let joined = member(room, alice(), &public.0, &[&create.0, &public.0], (4, 4));
	let joined = signed(services, &RoomVersionId::V11, joined)?;
	let target = sign(message(room, bob(), &joined.0, &creator_auth, (5, 5)))?;
	let late = sign(redaction(room, bob(), &target.0, &joined.0, &creator_auth, (5, 6)))?;
	let (target_id, late_id) = (target.0.clone(), late.0.clone());

	timeline_room(services, room, [create, creator_join, public, joined]).await?;
	receive(services, remote(), room, target).await?;

	let count = services
		.timeline
		.get_pdu_count(&target_id)
		.await?
		.into_unsigned();

	let record = || readable(services, "useridcount_notification", (alice(), count));
	let summaries = &services.db["roomid_spacehierarchy"];
	let summary = || summaries.get_blocking(room.as_bytes()).is_ok();
	let notification_count = || services.pusher.notification_count(alice(), room);

	summaries.insert(room, b"{}");

	assert!(record() && summary(), "the message notifies Alice");
	assert_eq!(notification_count().await, 1);
	assert_eq!(backfill(services, room, late).await?, Backfilled::Prepended);

	let copy = stored(services, &target_id).await?;
	let original = services
		.retention
		.get_original_pdu_json(&target_id)
		.await?;

	let position = services.timeline.get_pdu_count(&late_id).await?;

	assert_eq!(redacted_by(services, &target_id).await?, late_id.as_str(), "it applies");
	assert_eq!(copy["content"], json!({}), "stripping the message");
	assert_eq!(to_value(original)?["content"]["body"], "hello", "whose original is kept");
	assert!(!record(), "Alice's record goes");
	assert_eq!(notification_count().await, 0, "and her count");
	assert!(!summary(), "and the room's cached summary");
	assert!(!pending(services, room, [&target_id, &late_id]), "nothing waits");
	assert!(matches!(position, PduCount::Backfilled(_)), "the redaction is history");

	Ok(())
}

/// A redaction fetched after its message was fetched takes the message's words
/// out of the search index as well.
///
/// Backfill indexes a message in the write that places it, so the words are
/// there before the redaction comes.
#[tokio::test]
async fn a_fetched_redaction_strips_a_fetched_message() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!latefetched:remote.example");
	let Early { target, redaction } = early(services, room, bob()).await?;
	let (target_id, redaction_id) = (target.0.clone(), redaction.0.clone());
	let shortroomid = services.short.get_shortroomid(room).await?;
	let indexed = || services.db["tokenids"].count_prefix(&shortroomid);

	assert_eq!(backfill(services, room, target).await?, Backfilled::Prepended);
	assert_ne!(indexed().await, 0, "the message is indexed");
	assert_eq!(backfill(services, room, redaction).await?, Backfilled::Prepended);

	assert_eq!(redacted_by(services, &target_id).await?, redaction_id.as_str());
	assert_eq!(indexed().await, 0, "its words are gone");

	Ok(())
}

/// The sender of a fetched redaction is judged by the federation rule.
///
/// Erin, on another server, may not redact Bob's message, and nobody may redact
/// the create event. Both redactions are placed, change nothing and leave
/// nothing waiting. Carol, on Bob's server, may.
#[tokio::test]
async fn a_fetched_redaction_is_judged_by_its_sender() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let ours = room_id!("!lateours:remote.example");
	let theirs = room_id!("!lateother:remote.example");
	let from_carol = early(services, ours, carol()).await?;
	let from_erin = early(services, theirs, erin()).await?;

	for (room, Early { target, redaction }, text) in
		[(ours, from_carol, None), (theirs, from_erin, Some("hello"))]
	{
		let (target_id, redaction_id) = (target.0.clone(), redaction.0.clone());

		receive(services, remote(), room, target).await?;

		assert_eq!(backfill(services, room, redaction).await?, Backfilled::Prepended);

		let copy = stored(services, &target_id).await?;

		assert_eq!(copy["content"]["body"].as_str(), text, "{room}");
		assert!(!pending(services, room, [&target_id, &redaction_id]), "no row is left");
	}

	let (sign, [create, creator_join, public]) = signed_opening(services, ours)?;
	let creator_auth = [&create.0, &creator_join.0];
	let of_create = sign(redaction(ours, bob(), &create.0, &public.0, &creator_auth, (4, 9)))?;
	let of_create_id = of_create.0.clone();

	assert_eq!(backfill(services, ours, of_create).await?, Backfilled::Prepended);
	assert!(
		redacted_by(services, &create.0).await?.is_null(),
		"the create event stays whole"
	);
	assert!(!pending(services, ours, [&create.0, &of_create_id]), "with no row");

	Ok(())
}

/// An event that is redacted already keeps the redaction it records.
///
/// The fetched one stands before it in the room.
#[tokio::test]
async fn a_fetched_redaction_leaves_a_redacted_event_alone() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!latetwice:remote.example");
	let Early { target, redaction: first } = early(services, room, bob()).await?;
	let (sign, [create, creator_join, public]) = signed_opening(services, room)?;
	let creator_auth = [&create.0, &creator_join.0];
	let second = sign(redaction(room, bob(), &target.0, &public.0, &creator_auth, (4, 9)))?;
	let (target_id, first_id) = (target.0.clone(), first.0.clone());
	let second_id = second.0.clone();

	receive(services, remote(), room, target).await?;
	receive(services, remote(), room, first).await?;

	assert_eq!(redacted_by(services, &target_id).await?, first_id.as_str());
	assert_eq!(backfill(services, room, second).await?, Backfilled::Prepended);
	assert!(placed(services, &second_id).await?, "the second is placed");
	assert_eq!(
		redacted_by(services, &target_id).await?,
		first_id.as_str(),
		"and the first kept"
	);

	Ok(())
}

/// A fetched redaction of a thread's newest reply takes the reply off its root.
///
/// The root's stored summary counts the reply and shows it as the latest, so it
/// would go on serving the redacted text.
#[tokio::test]
async fn a_fetched_redaction_takes_a_reply_off_its_thread() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!latereply:remote.example");
	let (sign, [create, creator_join, public]) = signed_opening(services, room)?;
	let auth = [&create.0.clone(), &creator_join.0.clone()];
	let root = sign(message(room, bob(), &public.0, &auth, (4, 4)))?;
	let root_id = root.0.clone();
	let content = json!({
		"msgtype": "m.text",
		"body": "reply",
		"m.relates_to": { "rel_type": "m.thread", "event_id": root_id },
	});

	let reply = |prev, at| {
		sign(with_field(message(room, bob(), prev, &auth, at), "content", content.clone()))
	};

	let first = reply(&root_id, (5, 5))?;
	let last = reply(&first.0, (6, 6))?;
	let (first_id, last_id) = (first.0.clone(), last.0.clone());
	let late = sign(redaction(room, bob(), &last_id, &first_id, &auth, (6, 7)))?;

	timeline_room(services, room, [create, creator_join, public]).await?;

	for event in [root, first, last] {
		receive(services, remote(), room, event).await?;
	}

	let thread = async || -> Result<_> {
		let root = stored(services, &root_id).await?;
		let thread = &root["unsigned"]["m.relations"]["m.thread"];
		let latest = thread["latest_event"]["event_id"].clone();

		Ok((thread["count"].clone(), latest))
	};

	assert_eq!(thread().await?, (json!(2), json!(last_id)));
	assert_eq!(backfill(services, room, late).await?, Backfilled::Prepended);
	assert_eq!(thread().await?, (json!(1), json!(first_id)), "the reply before it is the last");

	Ok(())
}

/// A fetched redaction that was redacted itself still applies, and its event
/// records it without its text.
///
/// The redaction's own redaction came first and waits for it. It takes out the
/// reason given, which the redacted event would otherwise serve.
#[tokio::test]
async fn a_fetched_redaction_applies_as_it_was_redacted() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (ours, held) =
		(room_id!("!lateredacted:remote.example"), room_id!("!lateheld:remote.example"));

	for room in [ours, held] {
		let Early { target, .. } = early(services, room, bob()).await?;
		let (sign, [create, creator_join, public]) = signed_opening(services, room)?;
		let auth = [&create.0, &creator_join.0];
		let content = json!({ "redacts": target.0, "reason": "abuse" });
		let first = redaction(room, bob(), &target.0, &public.0, &auth, (4, 8));
		let first = sign(with_field(first, "content", content))?;
		let second = sign(redaction(room, bob(), &first.0, &public.0, &auth, (4, 9)))?;
		let (target_id, first_id) = (target.0.clone(), first.0.clone());

		if room == held {
			hold(services, room, &target).await?;
		} else {
			receive(services, remote(), room, target).await?;
		}

		assert_eq!(backfill(services, room, second).await?, Backfilled::Prepended);
		assert_eq!(backfill(services, room, first).await?, Backfilled::Prepended);

		let copy = stored(services, &target_id).await?;
		let because = &copy["unsigned"]["redacted_because"];

		assert_eq!(copy["content"], json!({}), "{room}: it applies");
		assert_eq!(because["event_id"], first_id.as_str(), "{room}");
		assert_eq!(
			because["content"],
			json!({ "redacts": target_id }),
			"{room}: without its text"
		);
	}

	Ok(())
}

/// When reading the redacted event or the room's power levels fails, backfill
/// leaves the redaction for a later offer.
///
/// A placed redaction is never offered again, so one placed over the fault would
/// leave Bob's message whole for good.
#[tokio::test]
async fn a_fetched_redaction_waits_out_a_read_fault() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let faults = [
		(room_id!("!latefault:remote.example"), &services.timeline.redaction_target),
		(room_id!("!latepower:remote.example"), &services.timeline.power_levels),
	];

	for (room, fault) in faults {
		let Early { target, redaction } = early(services, room, erin()).await?;
		let levels = moderated_by_erin(services, room, &redaction.1)?;
		let target_id = target.0.clone();

		receive(services, remote(), room, levels).await?;
		receive(services, remote(), room, target).await?;
		fault.fail();
		backfill(services, room, redaction.clone())
			.await
			.map(drop)
			.expect_err("the redaction is refused for the fault");

		fault.recover();
		assert_applies_when_offered_again(services, room, &target_id, redaction).await?;
	}

	Ok(())
}

/// Signs Bob's power levels for the room, under which Erin may redact.
///
/// The power levels and her `redaction` share a predecessor. Under the room version's
/// defaults she may not: she is on another server than Bob.
fn moderated_by_erin(
	services: &Services,
	room: &RoomId,
	redaction: &JsonValue,
) -> Result<SignedEvent> {
	let (sign, [create, creator_join, _]) = signed_opening(services, room)?;
	let bob = bob();

	sign(json!({
		"type": "m.room.power_levels",
		"state_key": "",
		"content": { "users": { (bob.as_str()): 100, (erin().as_str()): 50 } },
		"room_id": room,
		"sender": bob,
		"origin_server_ts": 5,
		"depth": 5,
		"prev_events": redaction["prev_events"],
		"auth_events": [create.0, creator_join.0],
	}))
}

/// Asserts that a redaction backfill left out applies once it is offered again.
///
/// It must also be out of the timeline until then, or the later offer would be
/// skipped as known.
async fn assert_applies_when_offered_again(
	services: &Services,
	room: &RoomId,
	target_id: &EventId,
	redaction: SignedEvent,
) -> Result {
	let redaction_id = redaction.0.clone();

	assert!(!placed(services, &redaction_id).await?, "it stays out");
	assert_eq!(backfill(services, room, redaction).await?, Backfilled::Prepended);
	assert_eq!(redacted_by(services, target_id).await?, redaction_id.as_str(), "and applies");

	Ok(())
}

/// Nothing older is placed past a redaction that a read fault kept out.
///
/// Once history reached the create event, nobody would ask for the redaction
/// again.
#[tokio::test]
async fn a_read_fault_holds_back_older_history() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let timeline = &services.timeline;
	let faults = [
		(room_id!("!latebatch:remote.example"), &timeline.redaction_target),
		(room_id!("!laterow:remote.example"), &timeline.target_row),
		(room_id!("!latestaged:remote.example"), &timeline.staged_target_row),
	];

	for (room, fault) in faults {
		let Early { target, redaction } = early(services, room, bob()).await?;
		let (sign, [create, creator_join, public]) = signed_opening(services, room)?;
		let creator_auth = [&create.0, &creator_join.0];
		let older = sign(message(room, bob(), &public.0, &creator_auth, (4, 9)))?;
		let answer = [to_raw_value(&redaction.1)?, to_raw_value(&older.1)?];
		let ingest = || {
			timeline
				.backfill_pdus(room, remote(), answer.to_vec())
				.boxed() // size firewall
		};

		receive(services, remote(), room, target.clone()).await?;
		fault.fail();

		assert_eq!(ingest().await, Err(0), "{room}: the answer is left for a later request");
		assert!(!placed(services, &older.0).await?, "{room}: the older message with it");

		fault.recover();

		assert_eq!(ingest().await, Ok(2), "{room}: which takes both");
		assert_eq!(redacted_by(services, &target.0).await?, redaction.0.as_str(), "{room}");
	}

	Ok(())
}

/// A fetched redaction whose event is placed while it waits for the event's
/// guard is deferred, and applies when it is offered again.
///
/// Applying it takes the room's state lock ahead of that guard, and only a
/// redaction whose event is placed takes it.
#[tokio::test]
async fn a_redaction_of_an_event_placed_meanwhile_is_deferred() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!latemeanwhile:remote.example");
	let Early { target, redaction } = early(services, room, bob()).await?;
	let target_id = target.0.clone();

	receive(services, remote(), room, target).await?;

	let positions = &services.db["eventid_pduid"];
	let position = services.timeline.get_pdu_id(&target_id).await?;

	positions.remove(&target_id);

	let guard = services
		.timeline
		.mutex_event
		.lock(&*target_id)
		.await;

	let placement = async { positions.insert(&target_id, position.as_bytes()) };
	let offered = backfill(services, room, redaction.clone()).boxed(); // size firewall
	let deferred = released_after(guard, placement, offered).await?;

	assert_eq!(deferred, Backfilled::Deferred);
	assert_applies_when_offered_again(services, room, &target_id, redaction).await
}

/// A redaction the room's policy server refused is marked and changes nothing.
///
/// Marking it takes the room's state lock, as applying it would, so a redaction
/// that took the lock before it was checked would wait for itself.
#[tokio::test]
async fn a_refused_fetched_redaction_is_marked() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!laterefused:remote.example");
	let Early { target, redaction } = early(services, room, carol()).await?;
	let policy = policy(services, room, &redaction.1)?;
	let (target_id, redaction_id) = (target.0.clone(), redaction.0.clone());
	let refused = json!({ "Refused": { "until_secs": u64::MAX } });

	receive(services, remote(), room, target).await?;
	receive(services, remote(), room, policy).await?;
	set_membership(services, room, erin(), MembershipState::Join).await?;
	services.db["eventid_policysigstate"].raw_put(redaction_id.as_str(), Cbor(&refused));

	let offered = backfill(services, room, redaction).boxed(); // size firewall
	let skipped = timeout(Duration::from_secs(30), offered)
		.await
		.expect("the refusal waits for no lock of its own")?;

	assert_eq!(skipped, Backfilled::Skipped);
	assert!(soft_failed(services, &redaction_id).await?, "it is marked");
	assert!(redacted_by(services, &target_id).await?.is_null(), "and the message is whole");

	Ok(())
}
