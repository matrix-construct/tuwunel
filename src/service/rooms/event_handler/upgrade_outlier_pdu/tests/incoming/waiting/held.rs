//! A redaction reaches the copy of its event held outside the timeline.
//!
//! A held redaction alone keeps its content: it still has to match its hash when
//! the event it names arrives.

use std::{iter::once, sync::Arc};

use ruma::{
	RoomId, RoomVersionId,
	events::{StateEventType, room::member::MembershipState},
	room_id,
	signatures::Verified,
};
use serde_json::{from_value, json};
use tuwunel_core::{Err, Result, config::Figment, utils::time::now_millis};
use tuwunel_matrix::PduEvent;

use super::{
	super::{
		SignedEvent, backfill, bob, carol, member, message, opened,
		pending::{erin, redacted_by, signed_opening},
		redaction, remote,
		replaced::hold,
		stored,
	},
	Early, early, pending, placed, redaction_of, soft_failed,
	weighed::policy,
};
use crate::{
	Services,
	rooms::{
		spaces::{Accessibility, Identifier},
		timeline::Backfilled,
	},
	test_utils::{
		alice, compress_state, fixture, receive, remote_create, remote_key, remote_signed,
		save_room_state, set_membership, signed, timeline_room, with_field,
	},
};

/// A message stored outside the timeline is redacted by a redaction that came
/// first, once it shows that the redaction's sender may redact it.
///
/// Erin's redaction leaves it whole, and Carol's strips it and keeps its
/// original. The rows stay for the message's placement.
#[tokio::test]
async fn a_waiting_redaction_reaches_a_held_message() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let ours = room_id!("!heldours:remote.example");
	let theirs = room_id!("!heldother:remote.example");
	let from_carol = early(services, ours, carol()).await?;
	let from_erin = early(services, theirs, erin()).await?;

	for (room, Early { target, redaction }, text) in
		[(ours, from_carol, None), (theirs, from_erin, Some("hello"))]
	{
		let origin = if text.is_some() { erin().server_name() } else { remote() };
		let redaction_id = redaction.0.clone();

		receive(services, origin, room, redaction).await?;
		hold(services, room, &target).await?;

		let copy = stored(services, &target.0).await?;
		let original = services
			.retention
			.get_original_pdu_json(&target.0)
			.await;

		assert_eq!(copy["content"]["body"].as_str(), text, "{room}");
		assert_eq!(original.is_ok(), text.is_none(), "an original only of a stripped one");
		assert!(pending(services, room, [&target.0, &redaction_id]), "the row stays");
	}

	Ok(())
}

/// A redaction applied to a held message stays applied, though its sender loses
/// the power to redact and the message is sent again whole.
///
/// Neither a storage fault nor the message's placement brings its text back.
#[tokio::test]
async fn an_applied_redaction_outlives_its_senders_power() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!demoted:remote.example");
	let origin = erin().server_name();
	let key = remote_key(services, origin)?;
	let (sign, [create, creator_join, public]) = signed_opening(services, room)?;
	let sign_other = |event| remote_signed(origin, &key, &RoomVersionId::V11, event);
	let joined = member(room, erin(), &public.0, &[&create.0, &public.0], (4, 4));
	let joined = sign_other(joined)?;
	let creator_auth = [&create.0, &creator_join.0];
	let erin_auth = [&create.0, &joined.0];
	let target = sign_other(message(room, erin(), &joined.0, &erin_auth, (5, 5)))?;
	let redaction = sign(redaction(room, bob(), &target.0, &joined.0, &creator_auth, (5, 6)))?;
	let demotion = sign(json!({
		"type": "m.room.power_levels",
		"state_key": "",
		"content": { "users": { bob(): 0 }, "redact": 50 },
		"room_id": room,
		"sender": bob(),
		"origin_server_ts": 7,
		"depth": 6,
		"prev_events": [redaction.0],
		"auth_events": creator_auth,
	}))?;

	let whole = from_value(with_field(target.1.clone(), "event_id", json!(target.0)))?;
	let (target_id, redaction_id) = (target.0.clone(), redaction.0.clone());
	let content = async || {
		stored(services, &target_id)
			.await
			.map(|copy| copy["content"].clone())
	};

	timeline_room(services, room, [create, creator_join, public, joined]).await?;
	hold(services, room, &target).await?;

	assert_eq!(content().await?["body"], "hello", "the message is held whole");

	receive(services, remote(), room, redaction).await?;

	assert_eq!(content().await?, json!({}), "until Bob redacts it");

	let stepped_down = receive(services, remote(), room, demotion)
		.await?
		.is_some();

	assert!(stepped_down, "Bob steps down");

	hold(services, room, &target).await?;

	assert_eq!(content().await?, json!({}), "a whole copy changes nothing");

	services.timeline.pending_rows.fail();
	services
		.timeline
		.add_verified_outlier(&target_id, &whole, &Verified::All)
		.await;

	services.timeline.pending_rows.recover();

	assert_eq!(content().await?, json!({}), "nor does a join during a fault");

	receive(services, origin, room, target).await?;

	assert!(placed(services, &target_id).await?, "the message is placed");
	assert_eq!(content().await?, json!({}), "without its text");
	assert_eq!(redacted_by(services, &target_id).await?, redaction_id.as_str(), "redacted");

	Ok(())
}

/// A redaction applied to a held message stays applied when it is offered again
/// and refused.
///
/// The room chose a policy server in between, which gives no verdict on it. What
/// counts is that the redaction was valid when it was applied.
#[tokio::test]
async fn an_applied_redaction_outlives_its_own_refusal() -> Result {
	let config =
		Figment::new().merge(("federation.forbidden_remote_server_names", [r"^other\.example$"]));

	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!reoffered:remote.example");
	let Early { target, redaction } = early(services, room, carol()).await?;
	let policy = policy(services, room, &redaction.1)?;
	let (target_id, redaction_id) = (target.0.clone(), redaction.0.clone());

	receive(services, remote(), room, redaction.clone()).await?;
	hold(services, room, &target).await?;

	assert_eq!(stored(services, &target_id).await?["content"], json!({}), "it is redacted");

	set_membership(services, room, erin(), MembershipState::Join).await?;
	receive(services, remote(), room, policy).await?;
	services
		.event_handler
		.clear_delivery_backoff(&redaction_id)
		.await;

	receive(services, remote(), room, redaction).await?;

	assert!(!placed(services, &redaction_id).await?, "the redaction is refused");

	hold(services, room, &target).await?;

	assert_eq!(stored(services, &target_id).await?["content"], json!({}), "and still applied");
	assert_eq!(redacted_by(services, &target_id).await?, redaction_id.as_str(), "as before");

	Ok(())
}

/// A sticky message that arrives redacted gets no candidate row.
///
/// Its held copy could not pass the pipeline again when the room's state changes.
#[tokio::test]
async fn a_message_held_redacted_is_no_candidate() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (redacted, whole) =
		(room_id!("!redacted:remote.example"), room_id!("!whole:remote.example"));

	for (room, expected) in [(redacted, false), (whole, true)] {
		let Early { target, redaction } = early(services, room, carol()).await?;
		let sticky = with_field(target.1, "msc4354_sticky", json!({ "duration_ms": 3_600_000 }));
		let sticky = with_field(sticky, "origin_server_ts", json!(now_millis()));
		let pdu = with_field(sticky.clone(), "event_id", json!(target.0));
		let pdu: PduEvent = from_value(pdu)?;

		if !expected {
			receive(services, remote(), room, redaction).await?;
		}

		hold(services, room, &(target.0, sticky)).await?;

		let candidate = services.sticky.prepare_withhold(room, &pdu).await;

		assert_eq!(candidate.is_some(), expected, "{room}");

		services.timeline.held_copy.fail();

		let candidate = services.sticky.prepare_withhold(room, &pdu).await;

		services.timeline.held_copy.recover();

		assert!(candidate.is_some(), "a copy that cannot be read keeps its candidate");
	}

	Ok(())
}

/// A redaction that backfill places redacts the held copy of its event as well,
/// when its sender may redact it.
///
/// Backfill judges no sender, so Erin's redaction is placed too and leaves the
/// message whole. Both rows stay for the message's placement.
#[tokio::test]
async fn a_backfilled_redaction_reaches_a_held_message() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let ours = room_id!("!backfilledours:remote.example");
	let theirs = room_id!("!backfilledother:remote.example");
	let from_carol = early(services, ours, carol()).await?;
	let from_erin = early(services, theirs, erin()).await?;

	for (room, Early { target, redaction }, text) in
		[(ours, from_carol, None), (theirs, from_erin, Some("hello"))]
	{
		let redaction_id = redaction.0.clone();

		hold(services, room, &target).await?;

		services.timeline.held_copy.fail();
		backfill(services, room, redaction.clone())
			.await
			.map(drop)
			.expect_err("a message that cannot be read is no reason to pass it over");

		services.timeline.held_copy.recover();

		assert!(!pending(services, room, [&target.0, &redaction_id]), "nothing is stored");
		assert!(matches!(backfill(services, room, redaction).await?, Backfilled::Prepended));

		let copy = stored(services, &target.0).await?;
		let original = services
			.retention
			.get_original_pdu_json(&target.0)
			.await;

		assert_eq!(copy["content"]["body"].as_str(), text, "{room}");
		assert_eq!(original.is_ok(), text.is_none(), "an original only of a stripped one");
		assert!(pending(services, room, [&target.0, &redaction_id]), "the row stays");
	}

	Ok(())
}

/// A backfilled redaction removes a held child from its space's cached listing.
///
/// A join over federation leaves the room's state held: current, and outside the
/// timeline.
#[tokio::test]
#[tracing::instrument(level = "debug")]
async fn a_backfilled_redaction_unlists_a_held_child() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!space:remote.example");
	let child = room_id!("!child:remote.example");
	let (sign, _) = signed_opening(services, room)?;
	let space = json!({ "room_version": "11", "type": "m.space" });
	let create = sign(with_field(remote_create(room, bob()), "content", space))?;
	let [creator_join, public] = opened(&sign, room, &create.0)?;
	let creator_auth = [&create.0, &creator_join.0];
	let joined = member(room, alice(), &public.0, &[&create.0, &public.0], (4, 4));
	let joined = signed(services, &RoomVersionId::V11, joined)?;
	let link = sign(json!({
		"type": "m.space.child",
		"state_key": child,
		"content": { "via": ["remote.example"] },
		"room_id": room,
		"sender": bob(),
		"origin_server_ts": 5,
		"depth": 4,
		"prev_events": [public.0],
		"auth_events": creator_auth,
	}))?;

	let late = sign(redaction(room, bob(), &link.0, &public.0, &creator_auth, (4, 6)))?;
	let listed = async || {
		let listing = services
			.spaces
			.get_summary_and_children(room, &Identifier::UserId(alice()), &[])
			.await?;

		let Accessibility::Accessible(listing) = listing else {
			return Err!("the public space is not shown");
		};

		Ok(listing.children_state.len())
	};

	services
		.users
		.create(alice(), Some("password"), None)
		.await?;

	timeline_room(services, room, [create, creator_join, public, joined]).await?;
	hold_child(services, room, child, &link).await?;

	assert_eq!(listed().await?, 1, "the child is listed, and the listing cached");
	assert_eq!(backfill(services, room, late).await?, Backfilled::Prepended);
	assert_eq!(listed().await?, 0, "the redaction takes the child out");

	Ok(())
}

/// Holds a space's child event and adds it to the room's current state.
///
/// A redaction of an event with a timeline position takes another path, so the
/// event must not get one.
#[tracing::instrument(level = "debug", skip_all)]
async fn hold_child(
	services: &Services,
	room: &RoomId,
	child: &RoomId,
	link: &SignedEvent,
) -> Result {
	hold(services, room, link).await?;

	let kind = StateEventType::SpaceChild;
	let entry = compress_state(services, &kind, child.as_str(), &link.0).await;
	let current = services
		.state
		.get_room_shortstatehash(room)
		.await?;

	let snapshots = services
		.state_compressor
		.load_shortstatehash_info(current)
		.await?;

	let state = snapshots
		.last()
		.expect("the room has a state")
		.full_state
		.iter()
		.copied()
		.chain(once(entry))
		.collect();

	save_room_state(services, room, Arc::new(state))
		.await
		.map(drop)
}

/// A redaction that waited applies when its message arrives, though a later
/// offer of it was refused meanwhile.
///
/// The redaction was valid when it became pending. The policy server gives no
/// verdict on either event, so both stay out of the timeline, the message held
/// without its text.
#[tokio::test]
async fn a_waiting_redaction_outlives_a_later_refusal() -> Result {
	let config =
		Figment::new().merge(("federation.forbidden_remote_server_names", [r"^other\.example$"]));

	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!refusedlater:remote.example");
	let Early { target, redaction } = early(services, room, carol()).await?;
	let policy = policy(services, room, &redaction.1)?;
	let (target_id, redaction_id) = (target.0.clone(), redaction.0.clone());

	receive(services, remote(), room, redaction.clone()).await?;
	set_membership(services, room, erin(), MembershipState::Join).await?;
	receive(services, remote(), room, policy).await?;
	services
		.event_handler
		.clear_delivery_backoff(&redaction_id)
		.await;

	receive(services, remote(), room, redaction).await?;
	receive(services, remote(), room, target).await?;

	assert!(soft_failed(services, &target_id).await?, "the message is withheld");
	assert_eq!(stored(services, &target_id).await?["content"], json!({}), "and redacted");
	assert_eq!(redacted_by(services, &target_id).await?, redaction_id.as_str(), "by it");

	assert!(!placed(services, &redaction_id).await?, "which stays out of the timeline");

	Ok(())
}

/// Carol's redaction of her own waiting redaction leaves the held copy whole, so
/// hers still follows its message into the timeline.
///
/// A redacted copy no longer matches its hash, and the pipeline would refuse it.
#[tokio::test]
async fn a_waiting_redaction_survives_its_own_redaction() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!survives:remote.example");
	let Early { target, redaction: first } = early(services, room, carol()).await?;
	let second = redaction_of(services, room, &first)?;
	let (target_id, first_id, second_id) = (target.0.clone(), first.0.clone(), second.0.clone());

	receive(services, remote(), room, first.clone()).await?;
	receive(services, remote(), room, second).await?;

	assert!(placed(services, &second_id).await?, "a held redaction can be redacted");
	assert!(redacted_by(services, &first_id).await?.is_null(), "yet is held whole");

	receive(services, remote(), room, target).await?;
	services.event_handler.release_queued().await;

	assert!(placed(services, &first_id).await?, "it follows its message");
	assert_eq!(redacted_by(services, &target_id).await?, first_id.as_str(), "which it redacts");
	assert_eq!(redacted_by(services, &first_id).await?, second_id.as_str(), "redacted itself");

	Ok(())
}
