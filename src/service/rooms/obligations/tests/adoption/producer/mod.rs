//! A redaction that lets its target root a thread seeds the target's adoption
//! record in the rewrite's own write, then runs it before its append returns.
//!
//! The target identifies the record, and the redaction's count gates it. If the
//! producer's run fails, or an effect after the rewrite does, the record stays
//! outstanding for the runner.

use std::sync::atomic::Ordering;

use ruma::{
	EventId, OwnedEventId, RoomId, RoomVersionId, UserId,
	api::error::ErrorKind,
	event_id,
	events::{
		TimelineEventType,
		room::{
			create::RoomCreateEventContent,
			join_rules::{JoinRule, RoomJoinRulesEventContent},
			member::{MembershipState, RoomMemberEventContent},
		},
	},
	room_id, user_id,
};
use serde_json::{Value as JsonValue, from_value, json, to_value};
use tuwunel_core::{Result, config::Figment, utils::result::NotFound};
use tuwunel_matrix::pdu::{PduBuilder, PduCount, PduEvent, RawPduId};

use super::{
	super::{
		Exit, early, idle, normal, parked, store_pdu,
		worker::{outstanding_of, ran_until, retired, runs_now, with_worker},
	},
	Root, clear_records, creator, edited, joined_room, member, none_outstanding, other,
	participants, redaction_of, reply, restored, rewrite_with, summary,
};
use crate::{
	Services,
	rooms::{
		obligations::key::{adoption_gate, encode, gate, tag},
		timeline::{Rewrite, RoomMutexGuard},
	},
	test_utils::{Redaction, damage_root, fixture, pdu_json, phased_fixture, redact},
};

#[tokio::test]
async fn a_rewrite_seeds_the_roots_record_under_its_count() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!seed:localhost");
	let state_lock = joined_room(services, room).await?;
	let root = edited(services, room, &[member()], &state_lock).await?;
	let key = encode(&root.pdu_id, tag::ADOPT_REPLIES);

	clear_records(services).await;

	let permit = services.globals.next_count();
	let count = *permit;
	let staging = &mut services.obligations.staging(Some(permit));
	let seeded = rewrite_with(services, room, &root.event_id, &state_lock, staging).await?;

	assert_eq!(seeded, Some(root.pdu_id), "the rewrite names the root it seeded");
	assert_eq!(
		outstanding_of(services, tag::ADOPT_REPLIES).await?,
		[root.pdu_id],
		"one record, at the root's key"
	);

	let value = services.db["roomeffectpdu_obligation"]
		.get(&key)
		.await?;

	assert_eq!(adoption_gate(&value), count, "gated on the redaction's count, still held");

	let later = &mut services
		.obligations
		.staging(Some(services.globals.next_count()));

	let reseeded = rewrite_with(services, room, &root.event_id, &state_lock, later).await?;
	let value = services.db["roomeffectpdu_obligation"]
		.get(&key)
		.await?;

	assert_eq!(reseeded, None, "a second redaction finds no relation to strip");
	assert_eq!(adoption_gate(&value), count, "and seeds nothing over the first");

	Ok(())
}

#[tokio::test]
async fn a_failed_rewrite_seeds_nothing() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!unwritten:localhost");
	let state_lock = joined_room(services, room).await?;
	let root = edited(services, room, &[member()], &state_lock).await?;
	let json = services
		.timeline
		.get_pdu_json_from_id(&root.pdu_id)
		.await?;

	clear_records(services).await;
	services.db["pduid_pdu"].remove(&root.pdu_id);

	let staging = &mut services.obligations.staging(None);
	let rewrite = Rewrite {
		adoption: Some(staging),
		..Rewrite::default()
	};

	let rewritten = services
		.timeline
		.replace_redacted_pdu(&root.pdu_id, &json, rewrite)
		.await;

	assert!(rewritten.is_not_found(), "the target's row is gone, so the rewrite fails");
	assert!(none_outstanding(services).await?, "and seeds no record");

	Ok(())
}

#[tokio::test]
async fn a_restored_redaction_seeds_nothing() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!restored:localhost");
	let state_lock = joined_room(services, room).await?;
	let shortroomid = services.short.get_shortroomid(room).await?;
	let event = event_id!("$stripped:localhost");
	let stripped = pdu_json(event, room, creator(), "m.room.message", &json!({}));

	// Another server's database can hold redacted content with no record of it.
	store_pdu(services, room, event, normal(shortroomid, retired(services)), &stripped)?;

	let reason = redaction_of(services, room, event, &state_lock).await?;
	let rules = services
		.state
		.get_room_version_rules(room)
		.await?;

	clear_records(services).await;

	let restored = services
		.timeline
		.restore_redaction(event, &reason, &rules.redaction, &state_lock)
		.await?;

	assert!(restored, "the redaction is recorded on the stripped row");
	assert!(none_outstanding(services).await?, "seeding no adoption record");

	Ok(())
}

#[tokio::test]
async fn a_redaction_adopts_before_its_append_returns() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!live:localhost");
	let state_lock = joined_room(services, room).await?;
	let root = edited(services, room, &[member()], &state_lock).await?;

	redact_as(services, room, creator(), &root.event_id, &state_lock).await?;

	assert_eq!(
		summary(services, &root.event_id).await?["count"],
		json!(1),
		"the reply is adopted before the append returns"
	);

	assert!(
		outstanding_of(services, tag::ADOPT_REPLIES)
			.await?
			.is_empty(),
		"leaving no record"
	);

	assert_eq!(runs_now(services), [root.pdu_id], "in one run");
	assert_eq!(early(services), 0, "its hint sent once its count retired");

	let later = reply(services, room, other(), &root.event_id, &state_lock).await?;

	redact_as(services, room, other(), &later, &state_lock).await?;
	drop(state_lock);

	assert_eq!(summary(services, &root.event_id).await?["count"], json!(1));
	assert_eq!(
		participants(services, &root).await,
		[creator(), member(), other()],
		"the later replier stays listed, as when adoption ran inline"
	);

	Ok(())
}

#[tokio::test]
async fn a_failed_inline_adoption_is_left_to_the_runner() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!cutover:localhost");
	let state_lock = joined_room(services, room).await?;
	let root = edited(services, room, &[member()], &state_lock).await?;

	clear_records(services).await;
	services
		.obligations
		.hooks
		.failing
		.store(1, Ordering::Relaxed);

	redact_as(services, room, creator(), &root.event_id, &state_lock).await?;
	drop(state_lock);

	assert!(
		summary(services, &root.event_id).await?.is_null(),
		"the redaction returns with nothing adopted"
	);

	assert_eq!(early(services), 0, "its hint sent once its count retired");

	assert!(parked(services).await?.is_empty(), "its record left unparked");

	let runs = adopted_by_runner(services, &root).await?;
	let adoptions = runs
		.iter()
		.filter(|&&run| run == root.pdu_id)
		.count();

	assert_eq!(adoptions, 1, "the runner adopts it in one run");

	Ok(())
}

#[tokio::test]
async fn a_redaction_whose_effects_fail_leaves_its_adoption_to_the_runner() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!failing:localhost");
	let state_lock = joined_room(services, room).await?;
	let root = edited(services, room, &[member()], &state_lock).await?;
	let damaged = event_id!("$damaged:localhost");
	let thread = json!({ "rel_type": "m.thread", "event_id": damaged });
	let content = json!({ "redacts": root.event_id, "m.relates_to": thread });
	let redaction = Redaction {
		room,
		sender: creator(),
		target: &root.event_id,
		content,
	};

	damage_root(services, room, damaged).await?;
	clear_records(services).await;

	let redacted = redact(services, redaction, &state_lock).await;

	drop(state_lock);

	let error = redacted.expect_err("the redaction's thread names an unreadable root");

	assert_eq!(error.kind(), ErrorKind::InvalidParam, "{error}");
	assert!(relation(services, &root).await?.is_null(), "after its rewrite committed");

	assert!(
		summary(services, &root.event_id).await?.is_null(),
		"so the append returns before its inline run"
	);

	adopted_by_runner(services, &root).await?;

	Ok(())
}

#[tokio::test]
async fn a_running_worker_leaves_an_inline_adoption_alone() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!running:localhost");
	let state_lock = joined_room(services, room).await?;
	let root = edited(services, room, &[member()], &state_lock).await?;

	clear_records(services).await;

	with_worker(services, async move {
		// The worker, hinted at the staging's drop, waits for this state lock.
		redact_as(services, room, creator(), &root.event_id, &state_lock).await?;

		assert_eq!(runs_now(services), [root.pdu_id], "the append adopts inline");

		drop(state_lock);
		idle(&services.obligations.hooks.reads).await;

		let adoptions = runs_now(services)
			.into_iter()
			.filter(|&run| run == root.pdu_id)
			.count();

		assert_eq!(adoptions, 1, "and the worker, finding no record, adopts nothing again");
		assert_eq!(summary(services, &root.event_id).await?["count"], json!(1));

		Ok(())
	})
	.await
}

#[tokio::test]
async fn a_crash_after_the_rewrite_leaves_its_record_to_the_restart() -> Result {
	let Some((phase, fixture)) = phased_fixture(2, |_| Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!rewritten:localhost");

	if phase == 0 {
		let state_lock = joined_room(services, room).await?;
		let root = edited(services, room, &[member()], &state_lock).await?;

		clear_records(services).await;

		// The inline run exits at its commit, once the corked rewrite is durable.
		services
			.obligations
			.hooks
			.exit
			.set(Exit::Flushed)
			.expect("one exit per test");

		redact_as(services, room, creator(), &root.event_id, &state_lock).await?;
		panic!("the inline run exits the process first");
	}

	let records = outstanding_of(services, tag::ADOPT_REPLIES).await?;
	let [root_id] = records.as_slice() else {
		panic!("the rewrite's record outlives the crash, not {records:?}");
	};

	let root = restored(services, *root_id).await?;
	let redaction = services.timeline.latest_pdu_in_room(room).await?;

	assert_eq!(redaction.kind, TimelineEventType::RoomRedaction, "the redaction survives");
	assert!(relation(services, &root).await?.is_null(), "with its rewrite");

	assert!(
		summary(services, &root.event_id).await?.is_null(),
		"with nothing of the adoption written"
	);

	adopted_by_runner(services, &root).await?;

	Ok(())
}

#[tokio::test]
async fn a_root_whose_redaction_was_purged_still_adopts() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!purged:localhost");
	let state_lock = joined_room(services, room).await?;
	let root = edited(services, room, &[member()], &state_lock).await?;
	let shortroomid = services.short.get_shortroomid(room).await?;
	let redaction = event_id!("$remote:remote.test");
	let redaction_id = normal(shortroomid, retired(services));
	let content = json!({ "redacts": root.event_id });
	let reason = pdu_json(redaction, room, remote(), "m.room.redaction", &content);

	store_pdu(services, room, redaction, redaction_id, &reason)?;
	clear_records(services).await;

	let reason: PduEvent = from_value(reason)?;
	let seeded = services
		.timeline
		.redact_pdu(
			&root.event_id,
			&reason,
			shortroomid,
			&state_lock,
			&mut services.obligations.staging(None),
		)
		.await?;

	drop(state_lock);

	assert_eq!(seeded, Some(root.pdu_id), "the remote redaction seeds the root");

	let until = PduCount::Normal(gate(&redaction_id).saturating_add(1));
	let purged = services
		.timeline
		.purge_history(room, until, false)
		.await?;

	assert_eq!(purged, 1, "only the remote redaction is purged");
	assert!(
		services
			.timeline
			.get_pdu_id(redaction)
			.await
			.is_not_found(),
		"the redaction is gone"
	);

	adopted_by_runner(services, &root).await?;

	Ok(())
}

#[tokio::test]
async fn a_redacted_redaction_leaves_the_roots_record_whole() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!v10:localhost");
	let state_lock = joined_v10_room(services, room).await?;
	let root = edited(services, room, &[member()], &state_lock).await?;

	clear_records(services).await;
	services
		.obligations
		.hooks
		.failing
		.store(1, Ordering::Relaxed);

	let redaction = redact_as(services, room, creator(), &root.event_id, &state_lock).await?;
	let targeted = services.timeline.get_pdu_json(&redaction).await?;

	assert!(
		targeted.contains_key("redacts"),
		"a version 10 redaction names its target on top"
	);

	redact_as(services, room, creator(), &redaction, &state_lock).await?;
	drop(state_lock);

	let redacted = services.timeline.get_pdu_json(&redaction).await?;

	assert!(!redacted.contains_key("redacts"), "its own redaction strips that");

	adopted_by_runner(services, &root).await?;

	Ok(())
}

/// Runs the worker until it has run the root's record, returning its runs.
///
/// The root's record must be the one adoption outstanding, and the run must
/// adopt the root's one reply.
///
/// # Panics
///
/// When the root's record is missing or not the only adoption outstanding,
/// when the root does not run in time, or when its summary does not then count
/// one reply.
async fn adopted_by_runner(services: &Services, root: &Root) -> Result<Vec<RawPduId>> {
	assert_eq!(
		outstanding_of(services, tag::ADOPT_REPLIES).await?,
		[root.pdu_id],
		"the root's record is the one adoption outstanding"
	);

	let runs =
		with_worker(services, ran_until(services, |runs| runs.contains(&root.pdu_id))).await;

	assert_eq!(
		summary(services, &root.event_id).await?["count"],
		json!(1),
		"the runner adopts the root's reply"
	);

	Ok(runs)
}

/// Returns the relation the root's stored content carries, null once its
/// rewrite has stripped it.
async fn relation(services: &Services, root: &Root) -> Result<JsonValue> {
	let json = services
		.timeline
		.get_pdu_json_from_id(&root.pdu_id)
		.await?;

	Ok(to_value(json)?["content"]["m.relates_to"].clone())
}

async fn redact_as(
	services: &Services,
	room: &RoomId,
	sender: &UserId,
	target: &EventId,
	state_lock: &RoomMutexGuard,
) -> Result<OwnedEventId> {
	let content = json!({ "redacts": target });
	let redaction = Redaction { room, sender, target, content };

	redact(services, redaction, state_lock).await
}

/// Creates `room` at room version 10 with the creator and the member joined,
/// returning its state lock.
///
/// A redaction there names its target at the event's top level.
async fn joined_v10_room(services: &Services, room: &RoomId) -> Result<RoomMutexGuard> {
	let _short_id = services
		.short
		.get_or_create_shortroomid(room)
		.await?;

	let (creator, member) = (creator(), member());
	let state_lock = services.state.mutex.lock(room).await;
	let create = RoomCreateEventContent {
		room_version: RoomVersionId::V10,
		..RoomCreateEventContent::new_v1(creator.to_owned())
	};

	let join = RoomMemberEventContent::new(MembershipState::Join);
	let rules = RoomJoinRulesEventContent::new(JoinRule::Public);
	let events = [
		(creator, PduBuilder::state("", &create)),
		(creator, PduBuilder::state(creator.as_str(), &join)),
		(creator, PduBuilder::state("", &rules)),
		(member, PduBuilder::state(member.as_str(), &join)),
	];

	for (sender, builder) in events {
		services
			.timeline
			.build_and_append_pdu(builder, sender, room, &state_lock)
			.await?;
	}

	Ok(state_lock)
}

fn remote() -> &'static UserId { user_id!("@remote:remote.test") }
