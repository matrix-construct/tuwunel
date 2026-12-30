//! When a redaction lets an event root a thread, the worker adopts the root's
//! unredacted replies.
//!
//! Its run takes the room's state lock, then its root's; its gate, the count of
//! the redaction that seeded it, is read from its value and tested under those
//! locks. The root's summary, participants and listing commit with the
//! record's deletes, in both maps when the root waits in both.

mod producer;

use std::{pin::pin, sync::atomic::Ordering};

use futures::{StreamExt, TryFutureExt, TryStreamExt};
use ruma::{
	EventId, OwnedEventId, OwnedUserId, RoomId, UserId,
	events::{
		TimelineEventType,
		room::member::{MembershipState, RoomMemberEventContent},
	},
	room_id,
	serde::Raw,
	user_id,
};
use serde_json::{Value as JsonValue, from_value, json, to_value};
use tuwunel_core::{
	Result,
	arrayvec::ArrayVec,
	config::Figment,
	utils::{IterStream, OptionExt, result::NotFound},
};
use tuwunel_database::Deserialized;
use tuwunel_matrix::pdu::{PduBuilder, PduCount, PduEvent, RawPduId};

use super::{
	super::{
		Effect, Staging,
		key::{adoption, adoption_gate, encode, lane, park, tag},
		runner::{Held, Outcome, Record},
	},
	Exit, backfilled, parked, tick,
	worker::{
		crash_at, outstanding_of, ran, ran_until, reached_commit, reached_park, retired,
		runs_now, with_worker,
	},
};
use crate::{
	Services,
	globals::Permit,
	rooms::{threads::activity_key, timeline::RoomMutexGuard},
	test_utils::{Redaction, fixture, invite, phased_fixture, redact, released_after, send},
};

type Rows = (JsonValue, Vec<OwnedUserId>, Option<PduCount>);

struct Root {
	event_id: OwnedEventId,
	pdu_id: RawPduId,
	replies: Vec<OwnedEventId>,
}

#[tokio::test]
async fn a_record_adopts_its_roots_replies_and_reruns_alike() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let [root] = set_up(services, room_id!("!adopt:localhost"), [&[creator(), member()]]).await?;
	let shortroomid = u64::from_be_bytes(root.pdu_id.shortroomid());
	let gone = backfilled(shortroomid, -i64::try_from(retired(services))?);

	assert!(
		summary(services, &root.event_id).await?.is_null(),
		"the replies wait unrecorded"
	);

	seed_retired(services, &gone, retired(services));
	seed_retired(services, &root.pdu_id, retired(services));

	with_worker(services, async {
		let runs = ran(services, 1).await;
		let summary = summary(services, &root.event_id).await?;
		let latest = &root.replies[1];

		assert_eq!(runs, [root.pdu_id], "one run adopts the root");
		assert_eq!(
			(&summary["count"], &summary["latest_event"]["event_id"]),
			(&json!(2), &json!(latest)),
			"both replies count, the newer as the latest"
		);

		assert_eq!(participants(services, &root).await, [creator(), member()]);

		let latest = services.timeline.get_pdu_count(latest).await?;

		assert_eq!(listed(services, &root).await?, Some(latest), "listed at the newer reply");
		assert!(none_outstanding(services).await?, "the gone root's record goes too");
		assert_eq!(
			services
				.obligations
				.counters
				.gone
				.load(Ordering::Relaxed),
			1,
			"counted as gone"
		);

		let first = rows(services, &root).await?;

		seed_retired(services, &root.pdu_id, retired(services));
		ran(services, 2).await;

		assert_eq!(rows(services, &root).await?, first, "a second run leaves the same rows");

		Ok(())
	})
	.await
}

#[tokio::test]
async fn adoption_records_replies_as_their_arrivals_did() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!arrivals:localhost");
	let state_lock = joined_room(services, room).await?;
	let text = json!({ "msgtype": "m.text", "body": "root" });
	let event_id = send(services, room, creator(), text, &state_lock).await?;
	let pdu_id = services.timeline.get_pdu_id(&event_id).await?;
	let root = Root { event_id, pdu_id, replies: Vec::new() };

	// The senders after the first arrive out of name order.
	for sender in [member(), other(), guest(), creator(), member()] {
		reply(services, room, sender, &root.event_id, &state_lock).await?;
	}

	let relation = json!({ "rel_type": "m.annotation", "event_id": root.event_id, "key": "+1" });
	let reaction = PduBuilder {
		event_type: TimelineEventType::Reaction,
		content: Raw::new(&from_value(json!({ "m.relates_to": relation }))?)?,
		..PduBuilder::default()
	};

	services
		.timeline
		.build_and_append_pdu(reaction, creator(), room, &state_lock)
		.await?;

	drop(state_lock);
	clear_records(services).await;

	let arrived = rows(services, &root).await?;
	let listed_count = arrived.2.expect("the arrivals list the thread");

	services.db["threadactivityid_rootid"].remove(&activity_key(root.pdu_id, listed_count));
	services.db["threadid_userids"].remove(&root.pdu_id);
	services.db["threadrootid_latestcount"].remove(&root.pdu_id);
	seed_retired(services, &root.pdu_id, retired(services));
	with_worker(services, ran(services, 1)).await;

	assert_eq!(
		rows(services, &root).await?,
		arrived,
		"the summary, participants and listing are those the replies' arrivals left"
	);

	Ok(())
}

#[tokio::test]
async fn appends_missing_senders_after_stored_participants() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!lacks:localhost");
	let [root] = set_up(services, room, [&[member(), creator()]]).await?;

	services.db["threadid_userids"].insert(&root.pdu_id, guest().as_bytes());
	seed_retired(services, &root.pdu_id, retired(services));
	with_worker(services, ran(services, 1)).await;

	assert_eq!(
		participants(services, &root).await,
		[guest(), member(), creator()],
		"the stored list stands, joined by the senders it lacked"
	);

	Ok(())
}

#[tokio::test]
async fn an_adoptions_rows_and_both_deletes_share_one_batch() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let [root] = set_up(services, room_id!("!batch:localhost"), [&[member()]]).await?;
	let key = encode(&root.pdu_id, tag::ADOPT_REPLIES);
	let parked_gate = adoption(retired(services));

	services.db["roomeffectpdu_parked"].insert(&key, park(u64::MAX, 1, &parked_gate));
	seed_retired(services, &root.pdu_id, retired(services));

	let pdu = services
		.timeline
		.get_pdu_from_id(&root.pdu_id)
		.await?;

	let value = services.db["roomeffectpdu_obligation"]
		.get(&key)
		.await?;

	let record = Record {
		held: Held::Outstanding,
		pdu_id: &root.pdu_id,
		key: &key,
	};

	let txn = services
		.obligations
		.adopt(&pdu, record, &value)
		.await?
		.expect("both rows' gates have retired");

	let keys: Vec<_> = txn
		.keys()
		.map(|(map, key)| (map.name().to_owned(), key.to_vec()))
		.collect();

	let reply = services
		.timeline
		.get_pdu_count(&root.replies[0])
		.await?;

	let root_id = root.pdu_id.as_bytes().to_vec();
	let expected = [
		("pduid_pdu", root_id.clone()),
		("threadid_userids", root_id.clone()),
		(
			"threadactivityid_rootid",
			activity_key(root.pdu_id, reply)
				.as_bytes()
				.to_vec(),
		),
		("threadrootid_latestcount", root_id),
		("roomeffectpdu_obligation", key.to_vec()),
		("roomeffectpdu_parked", key.to_vec()),
	];

	for (map, key) in expected {
		assert!(
			keys.contains(&(map.to_owned(), key)),
			"the root's rows and both records' deletes share one batch: {map} missing"
		);
	}

	Ok(())
}

#[tokio::test]
async fn a_pending_redaction_count_ends_the_lanes_pass() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!gate:localhost");
	let [waiting, later] = set_up(services, room, [&[member()], &[member()]]).await?;
	let elsewhere = services.globals.next_count();
	let staging = seed_held(services, &waiting.pdu_id);
	let key = encode(&waiting.pdu_id, tag::ADOPT_REPLIES);
	let lane = lane(&key);

	seed_retired(services, &later.pdu_id, retired(services));

	let (_, outcome) = services.obligations.step(lane, lane.head()).await;

	assert_eq!(outcome, Outcome::Ended(key), "its redaction's pending count ends the pass");
	assert!(runs_now(services).is_empty(), "nothing behind it runs");

	let summary = summary(services, &waiting.event_id).await;

	assert!(summary.as_ref().is_ok_and(JsonValue::is_null), "and it adopts nothing");

	let runs = with_worker(services, async {
		drop(staging);
		ran(services, 2).await
	})
	.await;

	assert_eq!(
		runs,
		[waiting.pdu_id, later.pdu_id],
		"the lane runs once the count retires, an older count still held elsewhere"
	);

	drop(elsewhere);

	Ok(())
}

#[tokio::test]
async fn a_root_behind_the_drain_still_runs() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!behind:localhost");
	let [older, newer] = set_up(services, room, [&[member()], &[member()]]).await?;

	let runs = with_worker(services, async {
		seed_retired(services, &newer.pdu_id, retired(services));
		ran(services, 1).await;
		seed_retired(services, &older.pdu_id, retired(services));
		ran(services, 2).await
	})
	.await;

	assert_eq!(runs, [newer.pdu_id, older.pdu_id], "the older root, seeded later, runs too");

	Ok(())
}

#[tokio::test]
async fn seeds_for_one_root_coalesce_on_the_later_count() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let [root] = set_up(services, room_id!("!coalesce:localhost"), [&[member()]]).await?;
	let (first, second) = (retired(services), retired(services));

	seed_retired(services, &root.pdu_id, first);
	seed_retired(services, &root.pdu_id, second);

	let rows: Vec<_> = services.db["roomeffectpdu_obligation"]
		.raw_stream()
		.map_ok(|(key, value)| (key.to_vec(), adoption_gate(value)))
		.try_collect()
		.await?;

	let key = encode(&root.pdu_id, tag::ADOPT_REPLIES).to_vec();

	assert_eq!(rows, [(key, second)], "one row, gated on the later seed");

	with_worker(services, ran(services, 1)).await;

	assert_eq!(runs_now(services), [root.pdu_id], "and one run");
	assert!(none_outstanding(services).await?, "no record remains");

	Ok(())
}

#[tokio::test]
async fn a_run_takes_the_roots_parked_row_too() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let [root] = set_up(services, room_id!("!both:localhost"), [&[member()]]).await?;
	let key = encode(&root.pdu_id, tag::ADOPT_REPLIES);

	services.db["roomeffectpdu_parked"]
		.insert(&key, park(u64::MAX, 1, &adoption(retired(services))));

	seed_retired(services, &root.pdu_id, retired(services));
	with_worker(services, ran(services, 1)).await;

	assert!(parked(services).await?.is_empty(), "the outstanding run deletes the parked row");
	assert!(none_outstanding(services).await?, "no record remains");
	assert_eq!(runs_now(services), [root.pdu_id], "one adoption covers both");

	Ok(())
}

#[tokio::test]
async fn a_parked_retry_waits_for_the_roots_later_seed() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let [root] = set_up(services, room_id!("!later:localhost"), [&[member()]]).await?;
	let key = encode(&root.pdu_id, tag::ADOPT_REPLIES);

	services.db["roomeffectpdu_parked"].insert(&key, park(0, 1, &adoption(retired(services))));

	let staging = seed_held(services, &root.pdu_id);

	with_worker(services, async {
		tick(services).await;

		assert!(runs_now(services).is_empty(), "the due parked row waits for the later seed");
		assert_eq!(parked(services).await?.len(), 1, "and stays parked");

		drop(staging);
		ran(services, 1).await;

		assert!(parked(services).await?.is_empty(), "the later seed's run deletes both rows");
		assert!(none_outstanding(services).await?, "no record remains");

		Ok(())
	})
	.await
}

#[tokio::test]
async fn an_outstanding_run_waits_for_the_roots_held_parked_seed() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let [root] = set_up(services, room_id!("!earlier:localhost"), [&[member()]]).await?;
	let key = encode(&root.pdu_id, tag::ADOPT_REPLIES);
	let lane = lane(&key);
	let held = services.globals.next_count();

	services.db["roomeffectpdu_parked"].insert(&key, park(u64::MAX, 1, &adoption(*held)));
	seed_retired(services, &root.pdu_id, retired(services));

	let (_, outcome) = services.obligations.step(lane, lane.head()).await;

	assert_eq!(outcome, Outcome::Ended(key), "the earlier seed's held count ends the pass");
	assert!(summary(services, &root.event_id).await?.is_null(), "and nothing is adopted");

	drop(held);

	let runs = with_worker(services, ran(services, 1)).await;

	assert_eq!(runs, [root.pdu_id], "once it retires, one run");
	assert!(parked(services).await?.is_empty(), "deletes the parked row");
	assert!(none_outstanding(services).await?, "and the outstanding one");

	Ok(())
}

#[tokio::test]
async fn an_adoption_waits_for_state_with_its_root_unlocked() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!state:localhost");
	let state_lock = joined_room(services, room).await?;
	let root = unadopted(services, room, &[member()], &state_lock).await?;

	clear_records(services).await;
	seed_retired(services, &root.pdu_id, retired(services));

	with_worker(services, async move {
		reached_park(services).await;

		let free = services
			.timeline
			.mutex_event
			.try_lock(&root.event_id)
			.is_ok();

		assert!(free, "its root's lock stays free while it waits for state");

		let outstanding = outstanding_of(services, tag::ADOPT_REPLIES).await?;

		assert_eq!(outstanding, [root.pdu_id], "it adopts nothing while state is held");

		drop(state_lock);
		ran(services, 1).await;

		let summary = summary(services, &root.event_id).await?;

		assert_eq!(summary["count"], json!(1), "it adopts once state is released");
		assert_eq!(
			participants(services, &root).await,
			[creator(), member()],
			"the root's sender heads the adopted list"
		);

		Ok(())
	})
	.await
}

#[tokio::test]
async fn a_reply_waits_for_a_held_adoption_and_counts_after_it() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!contend:localhost");
	let [root] = set_up(services, room, [&[member()]]).await?;
	let commit = services.obligations.hooks.commit.lock().await;

	seed_retired(services, &root.pdu_id, retired(services));

	with_worker(services, async move {
		reached_commit(services).await;

		// The run holds the room's state lock with its transition built.
		let state = services.state.mutex.lock(room);
		let state_lock = released_after(commit, async {}, state).await;

		reply(services, room, other(), &root.event_id, &state_lock).await?;
		drop(state_lock);

		let summary = summary(services, &root.event_id).await?;

		assert_eq!(summary["count"], json!(2), "the reply counts after the adoption, once");
		assert_eq!(
			participants(services, &root).await,
			[creator(), member(), other()],
			"and its sender joins after the adopted ones"
		);

		Ok(())
	})
	.await
}

#[tokio::test]
async fn a_reply_redacted_before_the_run_is_excluded() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!delayed:localhost");
	let [root] = set_up(services, room, [&[creator()]]).await?;
	let park = services.obligations.hooks.park.lock().await;

	seed_retired(services, &root.pdu_id, retired(services));

	with_worker(services, async move {
		reached_park(services).await;

		// The park keeps the run from taking the room's state lock meanwhile.
		let state_lock = services.state.mutex.lock(room).await;
		let reply = reply(services, room, member(), &root.event_id, &state_lock).await?;
		let content = json!({ "redacts": reply });
		let redaction = Redaction {
			room,
			sender: member(),
			target: &reply,
			content,
		};

		redact(services, redaction, &state_lock).await?;
		drop(state_lock);
		drop(park);
		ran_until(services, |runs| runs.contains(&root.pdu_id)).await;

		let summary = summary(services, &root.event_id).await?;

		assert_eq!(
			(&summary["count"], &summary["latest_event"]["event_id"]),
			(&json!(1), &json!(root.replies[0])),
			"the standing reply counts, as the latest"
		);

		assert_eq!(
			participants(services, &root).await,
			[creator()],
			"the replier whose only reply went is not listed"
		);

		let standing = services
			.timeline
			.get_pdu_count(&root.replies[0])
			.await?;

		assert_eq!(
			listed(services, &root).await?,
			Some(standing),
			"listed at the standing reply"
		);

		let participated = services
			.threads
			.user_participated(&root.event_id, member())
			.await;

		assert!(!participated, "nor counted as participating");

		Ok(())
	})
	.await
}

#[tokio::test]
async fn a_crash_before_the_commit_writes_nothing_and_runs_again() -> Result {
	let Some((phase, fixture)) = phased_fixture(2, |_| Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	if phase == 0 {
		let room = room_id!("!crash:localhost");
		let [root] = set_up(services, room, [&[creator(), member()]]).await?;

		seed_retired(services, &root.pdu_id, retired(services));

		return crash_at(services, Exit::Before).await;
	}

	let records = outstanding_of(services, tag::ADOPT_REPLIES).await?;
	let [root_id] = records.as_slice() else {
		panic!("one adoption record outlives the crash, not {records:?}");
	};

	let root = restored(services, *root_id).await?;

	assert_eq!(
		rows(services, &root).await?,
		(JsonValue::Null, Vec::new(), None),
		"nothing of it was written"
	);

	with_worker(services, ran(services, 1)).await;

	assert_eq!(summary(services, &root.event_id).await?["count"], json!(2), "it runs again");

	Ok(())
}

#[tokio::test]
async fn a_crash_after_the_commit_keeps_the_adoption_whole() -> Result {
	let Some((phase, fixture)) = phased_fixture(2, |_| Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!committed:localhost");

	if phase == 0 {
		let [root] = set_up(services, room, [&[creator(), member()]]).await?;

		seed_retired(services, &root.pdu_id, retired(services));

		return crash_at(services, Exit::After(1)).await;
	}

	assert!(none_outstanding(services).await?, "the record went with the commit");

	let keys: Vec<Vec<u8>> = services.db["threadrootid_latestcount"]
		.raw_keys()
		.map_ok(<[u8]>::to_vec)
		.try_collect()
		.await?;

	let [key] = keys.as_slice() else {
		panic!("one root listed after the commit, not {keys:?}");
	};

	let root_id = RawPduId::try_from_bytes(key).expect("a listed root's ID");
	let root = restored(services, root_id).await?;
	let (summary, participants, listed) = rows(services, &root).await?;

	assert_eq!(summary["count"], json!(2), "its summary,");
	assert_eq!(participants, [creator(), member()], "its participants");
	assert!(listed.is_some(), "and its listing survive together");

	Ok(())
}

/// Whether no record is outstanding, reading at most one key.
async fn none_outstanding(services: &Services) -> Result<bool> {
	let keys = services.db["roomeffectpdu_obligation"].raw_keys();
	let first = pin!(keys).try_next().await?;

	Ok(first.is_none())
}

/// Reads back the root at `pdu_id` after a restart.
///
/// Only the root's identity is restored; its `replies` are left empty.
async fn restored(services: &Services, pdu_id: RawPduId) -> Result<Root> {
	let pdu = services.timeline.get_pdu_from_id(&pdu_id).await?;

	Ok(Root {
		event_id: pdu.event_id,
		pdu_id,
		replies: Vec::new(),
	})
}

/// Creates `room` with the members joined and an unadopted root for each list
/// of reply senders, oldest first.
///
/// The setup's own records are cleared once its state lock is released.
async fn set_up<const N: usize>(
	services: &Services,
	room: &RoomId,
	senders: [&[&UserId]; N],
) -> Result<[Root; N]> {
	let state_lock = joined_room(services, room).await?;
	let roots: ArrayVec<_, N> = senders
		.into_iter()
		.stream()
		.then(|senders| unadopted(services, room, senders, &state_lock))
		.try_collect()
		.await?;

	drop(state_lock);
	clear_records(services).await;

	let roots = roots
		.into_inner()
		.unwrap_or_else(|_| unreachable!("one root per list of senders"));

	Ok(roots)
}

/// Creates `room` with the members joined, returning its state lock.
///
/// The caller appends its roots under the same lock before releasing it.
async fn joined_room(services: &Services, room: &RoomId) -> Result<RoomMutexGuard> {
	invite(services, room, creator(), member()).await?;

	let state_lock = services.state.mutex.lock(room).await;
	let invite = RoomMemberEventContent::new(MembershipState::Invite);
	let join = RoomMemberEventContent::new(MembershipState::Join);
	let invites = [other(), guest()]
		.into_iter()
		.map(|user| (creator(), PduBuilder::state(user.as_str(), &invite)));

	let joins = [member(), other(), guest()]
		.into_iter()
		.map(|user| (user, PduBuilder::state(user.as_str(), &join)));

	for (sender, builder) in invites.chain(joins) {
		services
			.timeline
			.build_and_append_pdu(builder, sender, room, &state_lock)
			.await?;
	}

	Ok(state_lock)
}

/// Sends an edit with a thread reply from each of `senders`, then rewrites the
/// edit as its redaction does without recording the replies.
///
/// The rewrite seeds the edit's adoption record, which stays outstanding until
/// the setup clears it.
async fn unadopted(
	services: &Services,
	room: &RoomId,
	senders: &[&UserId],
	state_lock: &RoomMutexGuard,
) -> Result<Root> {
	let root = edited(services, room, senders, state_lock).await?;

	rewrite(services, room, &root.event_id, state_lock).await?;

	Ok(root)
}

/// Sends an edit with a thread reply from each of `senders`.
///
/// While the edit is a relation's child its replies are accepted unrecorded.
async fn edited(
	services: &Services,
	room: &RoomId,
	senders: &[&UserId],
	state_lock: &RoomMutexGuard,
) -> Result<Root> {
	let text = json!({ "msgtype": "m.text", "body": "text" });
	let target = send(services, room, creator(), text.clone(), state_lock).await?;
	let replace = json!({ "rel_type": "m.replace", "event_id": target });
	let edit = json!({ "body": "* text", "m.new_content": text, "m.relates_to": replace });
	let event_id = send(services, room, creator(), edit, state_lock).await?;
	let replies = senders
		.iter()
		.copied()
		.stream()
		.then(|sender| reply(services, room, sender, &event_id, state_lock))
		.try_collect()
		.await?;

	let pdu_id = services.timeline.get_pdu_id(&event_id).await?;

	Ok(Root { event_id, pdu_id, replies })
}

async fn reply(
	services: &Services,
	room: &RoomId,
	sender: &UserId,
	root: &EventId,
	state_lock: &RoomMutexGuard,
) -> Result<OwnedEventId> {
	let thread = json!({ "rel_type": "m.thread", "event_id": root });
	let content = json!({ "msgtype": "m.text", "body": "reply", "m.relates_to": thread });

	send(services, room, sender, content, state_lock).await
}

/// Rewrites `target` as a redaction does, recording none of its replies.
///
/// The redaction itself is not appended, so no adoption follows the rewrite;
/// the record it seeds waits for the setup to clear it.
async fn rewrite(
	services: &Services,
	room: &RoomId,
	target: &EventId,
	state_lock: &RoomMutexGuard,
) -> Result {
	let staging = &mut services.obligations.staging(None);
	let root = rewrite_with(services, room, target, state_lock, staging).await?;

	assert!(root.is_some(), "the redaction lets the edit root a thread");

	Ok(())
}

/// Rewrites `target` as an unappended redaction does, staging through
/// `staging`, and returns the root whose adoption it seeded, if any.
///
/// The record is gated on the count `staging` owns, so a test holding that
/// permit decides when the record may run.
async fn rewrite_with(
	services: &Services,
	room: &RoomId,
	target: &EventId,
	state_lock: &RoomMutexGuard,
	staging: &mut Staging<'_>,
) -> Result<Option<RawPduId>> {
	let reason = redaction_of(services, room, target, state_lock).await?;
	let shortroomid = services.short.get_shortroomid(room).await?;

	services
		.timeline
		.redact_pdu(target, &reason, shortroomid, state_lock, staging)
		.await
}

/// Builds and signs the creator's redaction of `target` without appending it.
///
/// The target is named in the content and in the builder's own field, which
/// places it where the room's version reads it.
async fn redaction_of(
	services: &Services,
	room: &RoomId,
	target: &EventId,
	state_lock: &RoomMutexGuard,
) -> Result<PduEvent> {
	let builder = PduBuilder {
		event_type: TimelineEventType::RoomRedaction,
		content: Raw::new(&from_value(json!({ "redacts": target }))?)?,
		redacts: Some(target.to_owned()),
		..PduBuilder::default()
	};

	services
		.timeline
		.create_hash_and_sign_event(builder, creator(), room, state_lock)
		.map_ok(|(reason, _)| reason)
		.await
}

/// Clears the records the setup's events left.
///
/// They would otherwise count among the runs a test waits for, which are only
/// those it seeds.
async fn clear_records(services: &Services) {
	services.db["roomeffectpdu_obligation"]
		.clear()
		.await
		.expect("the test's own records are readable");
}

/// Commits an adoption record for `root` gated on the retired count `gate`.
///
/// The hint is sent immediately.
fn seed_retired(services: &Services, root: &RawPduId, gate: u64) {
	drop(seed(services, root, gate, None));
}

/// Commits an adoption record for `root` gated on a count the returned staging
/// holds.
///
/// Dropping the staging retires the count, then sends the hint.
fn seed_held<'a>(services: &'a Services, root: &RawPduId) -> Staging<'a> {
	let held = services.globals.next_count();

	seed(services, root, *held, Some(held))
}

/// Commits an adoption record for `root` gated on `gate`.
///
/// The record's hint is sent when the returned staging drops, so a test holding
/// it decides when the runner learns of the record.
fn seed<'a>(
	services: &'a Services,
	root: &RawPduId,
	gate: u64,
	permit: Option<Permit>,
) -> Staging<'a> {
	let mut txn = services.db.txn();
	let mut staging = services.obligations.staging(permit);

	staging.stage(&mut txn, root, Effect::AdoptReplies, &adoption(gate));
	txn.execute();
	staging
}

async fn rows(services: &Services, root: &Root) -> Result<Rows> {
	let summary = summary(services, &root.event_id).await?;
	let participants = participants(services, root).await;
	let listed = listed(services, root).await?;

	Ok((summary, participants, listed))
}

/// Returns the root's stored `m.thread` summary.
///
/// A root with none gives null.
async fn summary(services: &Services, root: &EventId) -> Result<JsonValue> {
	let pdu_id = services.timeline.get_pdu_id(root).await?;
	let pdu = services
		.timeline
		.get_pdu_json_from_id(&pdu_id)
		.await?;

	Ok(to_value(pdu)?["unsigned"]["m.relations"]["m.thread"].clone())
}

/// Returns the thread's participants as stored.
///
/// An unreadable row gives an empty list.
async fn participants(services: &Services, root: &Root) -> Vec<OwnedUserId> {
	services
		.threads
		.get_participants(&root.pdu_id)
		.await
		.unwrap_or_default()
}

/// Returns the count the thread is listed at.
///
/// A pointer alone does not list the thread: the activity row it names must
/// exist too.
async fn listed(services: &Services, root: &Root) -> Result<Option<PduCount>> {
	let count = services.db["threadrootid_latestcount"]
		.get(&root.pdu_id)
		.await
		.map_de(PduCount::from_unsigned)
		.optional()?;

	let listed = count
		.map_async(async |count| {
			let activity = activity_key(root.pdu_id, count);
			let row = services.db["threadactivityid_rootid"]
				.exists(&activity)
				.await;

			row.is_ok().then_some(count)
		})
		.await
		.flatten();

	Ok(listed)
}

fn creator() -> &'static UserId { user_id!("@creator:localhost") }

fn member() -> &'static UserId { user_id!("@member:localhost") }

fn other() -> &'static UserId { user_id!("@other:localhost") }

fn guest() -> &'static UserId { user_id!("@guest:localhost") }
