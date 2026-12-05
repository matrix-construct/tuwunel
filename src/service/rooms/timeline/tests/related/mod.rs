//! Checks that an event's relations commit with its row.
//!
//! When the event's mapping first notifies, a test reads the relation rows at
//! the mapped position. When a relation row first notifies, the test reads the
//! mapping, which catches an early write of that row.

use std::{
	iter::once,
	pin::{Pin, pin},
	sync::{Arc, OnceLock},
	task::{Wake, Waker},
	time::Duration,
};

use http::StatusCode;
use ruma::{
	CanonicalJsonObject, EventId, OwnedEventId, RoomId, UserId,
	api::error::ErrorKind,
	event_id,
	events::{
		relation::RelationType::Reference,
		room::member::{MembershipState, RoomMemberEventContent},
	},
	room_id,
	serde::Raw,
	user_id,
};
use serde::Serialize;
use serde_json::{Value, from_slice, from_value, json, to_vec};
use tokio::time::timeout;
use tuwunel_core::{Error, Result, config::Figment};
use tuwunel_database::Json;
use tuwunel_matrix::pdu::{PduBuilder, PduCount, PduEvent, PduId, RawPduId};

use super::{RoomMutexGuard, thread_summary};
use crate::{
	Services,
	rooms::pdu_metadata::typed_relations::{Derived, Tag, key},
	test_utils::{Redaction, fixture, invite, pdu_json, poll_once, redact, send},
};

/// A row probe's predicate that asks for the mapping alone.
type Mapped = fn(&Services, RawPduId) -> bool;

type Probe<Rows> = Arc<RowsAtWrite<Rows>>;

/// How long a test lets an operation run before it counts it as waiting.
///
/// An operation still pending at the deadline is taken to wait for the lock
/// the test holds.
const PARKED: Duration = Duration::from_millis(200);

/// A field no recording writes, which a thread's restart drops.
const STALE_FIELD: &str = "io.tuwunel.test.stale";

/// At the first notification, records whether the event's mapping is readable
/// and the relation rows at that position satisfy the test's predicate.
///
/// The mapping supplies the position the row keys hold, which the test cannot
/// know before the event's count is taken. The predicate runs while the
/// notifying write is the newest; a read after the append returns could also
/// see a later write.
struct RowsAtWrite<Rows> {
	services: Arc<Services>,
	event: OwnedEventId,
	rows: Rows,
	readable: OnceLock<bool>,
}

#[derive(Serialize)]
struct ThreadRelation<'a> {
	rel_type: &'static str,
	event_id: &'a EventId,
}

#[tokio::test]
async fn a_thread_reply_commits_its_relation_and_recording_with_its_row() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, creator) = (room_id!("!thread:localhost"), user_id!("@creator:localhost"));

	invite(services, room, creator, user_id!("@member:localhost")).await?;

	let state_lock = services.state.mutex.lock(room).await;
	let root = send(services, room, creator, text("root"), &state_lock).await?;
	let root_id = services.timeline.get_pdu_id(&root).await?;
	let (pdu, json) =
		build(services, room, creator, threaded(&root, "reply"), &state_lock).await?;

	let latest = pdu.event_id.clone();
	let rows = move |services: &Services, reply_id: RawPduId| {
		let root_key = root_id.as_bytes();

		readable(services, "tofrom_relation", &relation(root_id, reply_id))
			&& readable(services, "threadactivityid_rootid", reply_id.as_bytes())
			&& readable(services, "threadrootid_latestcount", root_key)
			&& readable(services, "threadid_userids", root_key)
			&& names_latest(services, root_id, &latest)
	};

	let reply = &pdu.event_id;
	let rows_at_mapping = rows_at_write(services, reply, rows);
	let mapping_at_recording = mapped_at_write(services, reply);
	let mapping_at_summary = mapped_at_write(services, reply);
	let mapping_watcher = pin!(services.db["eventid_pduid"].watch_raw_prefix_once(reply));
	let recording_watcher = pin!(services.db["threadid_userids"].watch_raw_prefix_once(root_id));
	let summary_watcher = pin!(services.db["pduid_pdu"].watch_raw_prefix_once(root_id));

	arm_watcher(mapping_watcher, &rows_at_mapping);
	arm_watcher(summary_watcher, &mapping_at_summary);
	arm_watcher(recording_watcher, &mapping_at_recording);

	append(services, &pdu, json, &state_lock).await?;

	let summary = thread_summary(services, &root).await?;

	assert_eq!(
		rows_at_mapping.readable.get(),
		Some(&true),
		"the relation, recording and root's summary rode the write"
	);

	assert_eq!(mapping_at_recording.readable.get(), Some(&true), "and none of them came first");
	assert_eq!(mapping_at_summary.readable.get(), Some(&true), "nor did the root's summary");
	assert_eq!(
		summary_position(&summary),
		(Some(1), Some(pdu.event_id.as_str())),
		"the root counts the reply as its latest"
	);

	Ok(())
}

#[tokio::test]
async fn an_edit_commits_its_typed_relation_with_its_row() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, creator) = (room_id!("!edit:localhost"), user_id!("@creator:localhost"));

	invite(services, room, creator, user_id!("@member:localhost")).await?;

	let state_lock = services.state.mutex.lock(room).await;
	let target = send(services, room, creator, text("text"), &state_lock).await?;
	let target_id = services.timeline.get_pdu_id(&target).await?;
	let (pdu, json) = build(services, room, creator, edit(&target), &state_lock).await?;
	let ts = u64::from(pdu.origin_server_ts);

	let rows = move |services: &Services, edit_id: RawPduId| {
		let shortroomid = u64::from_be_bytes(edit_id.shortroomid());
		let indexed =
			key(shortroomid, target_id.pdu_count(), Tag::Replace, ts, edit_id.pdu_count());

		readable(services, "tofrom_relation", &relation(target_id, edit_id))
			&& readable(services, "relatesto_typed", indexed.as_slice())
	};

	let rows_at_mapping = rows_at_write(services, &pdu.event_id, rows);
	let mapping_at_typed = mapped_at_write(services, &pdu.event_id);
	let mapping_watcher = pin!(services.db["eventid_pduid"].watch_raw_prefix_once(&pdu.event_id));
	let typed_watcher =
		pin!(services.db["relatesto_typed"].watch_raw_prefix_once(target_id.shortroomid()));

	arm_watcher(mapping_watcher, &rows_at_mapping);
	arm_watcher(typed_watcher, &mapping_at_typed);

	append(services, &pdu, json, &state_lock).await?;

	assert_eq!(rows_at_mapping.readable.get(), Some(&true), "the relations rode the write");
	assert_eq!(mapping_at_typed.readable.get(), Some(&true), "the typed one did not come first");

	Ok(())
}

#[tokio::test]
async fn a_reply_commits_its_relation_with_its_row() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, creator) = (room_id!("!reply:localhost"), user_id!("@creator:localhost"));

	invite(services, room, creator, user_id!("@member:localhost")).await?;

	let state_lock = services.state.mutex.lock(room).await;
	let target = send(services, room, creator, text("text"), &state_lock).await?;
	let target_id = services.timeline.get_pdu_id(&target).await?;
	let reply = json!({
		"msgtype": "m.text",
		"body": "reply",
		"m.relates_to": { "m.in_reply_to": { "event_id": target } },
	});

	let (pdu, json) = build(services, room, creator, reply, &state_lock).await?;
	let rows = move |services: &Services, reply_id| {
		readable(services, "tofrom_relation", &relation(target_id, reply_id))
	};

	let rows_at_mapping = rows_at_write(services, &pdu.event_id, rows);
	let mapping_at_relation = mapped_at_write(services, &pdu.event_id);
	let target_count = target_id.pdu_count().to_be_bytes();
	let mapping_watcher = pin!(services.db["eventid_pduid"].watch_raw_prefix_once(&pdu.event_id));
	let relation_watcher =
		pin!(services.db["tofrom_relation"].watch_raw_prefix_once(target_count));

	arm_watcher(mapping_watcher, &rows_at_mapping);
	arm_watcher(relation_watcher, &mapping_at_relation);

	append(services, &pdu, json, &state_lock).await?;

	assert_eq!(rows_at_mapping.readable.get(), Some(&true), "the relation rode the write");
	assert_eq!(mapping_at_relation.readable.get(), Some(&true), "and did not come first");

	Ok(())
}

/// An append reads its relations under the room's insert lock.
///
/// The test holds that lock while the reply waits for it, and places the thread
/// root meanwhile, as a backfill holding it would; the reply then finds it.
#[tokio::test]
async fn a_relation_read_waits_for_the_insert_lock() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, creator) = (room_id!("!backfilled:localhost"), user_id!("@creator:localhost"));
	let root = event_id!("$backfilled:localhost");

	invite(services, room, creator, user_id!("@member:localhost")).await?;

	let state_lock = services.state.mutex.lock(room).await;
	let (pdu, json) =
		build(services, room, creator, threaded(root, "reply"), &state_lock).await?;

	let insert_lock = services.timeline.mutex_insert.lock(room).await;
	let mut appending = pin!(append(services, &pdu, json, &state_lock));

	assert!(timeout(PARKED, &mut appending).await.is_err(), "the reply waits for the lock");

	let shortroomid = services.short.get_shortroomid(room).await?;
	let count = PduCount::Backfilled(-1);
	let root_id: RawPduId = PduId { shortroomid, count }.into();
	let (root_pdu, _) = message_with_id(root, room, creator, &text("root"))?;

	services.db["eventid_pduid"].insert(root.as_bytes(), root_id.as_bytes());
	services.db["pduid_pdu"].raw_put(root_id, Json(&root_pdu));
	drop(insert_lock);
	appending.await?;

	let summary = thread_summary(services, root).await?;

	assert_eq!(
		summary_position(&summary),
		(Some(1), Some(pdu.event_id.as_str())),
		"the root placed while the reply waited counts it"
	);

	Ok(())
}

/// A history purge deletes an event's row under the room's insert lock.
///
/// An append reading the event before its own write holds that lock through the
/// write, so a purge cannot delete the row in between and have it restored.
#[tokio::test]
async fn a_purge_waits_for_the_insert_lock() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, creator) = (room_id!("!purged:localhost"), user_id!("@creator:localhost"));

	invite(services, room, creator, user_id!("@member:localhost")).await?;

	let state_lock = services.state.mutex.lock(room).await;
	let message = send(services, room, creator, text("purged"), &state_lock).await?;
	let message_id = services.timeline.get_pdu_id(&message).await?;

	drop(state_lock);

	let insert_lock = services.timeline.mutex_insert.lock(room).await;
	let until = PduCount::max();
	let delete_local_events = true;
	let message_key = message_id.as_bytes();
	let purge = services
		.timeline
		.purge_history(room, until, delete_local_events);

	let mut purging = pin!(purge);

	assert!(timeout(PARKED, &mut purging).await.is_err(), "the purge waits for the lock");
	assert!(readable(services, "pduid_pdu", message_key), "with the row in place");

	drop(insert_lock);
	purging.await?;

	assert!(!readable(services, "pduid_pdu", message_key), "then deletes it");

	Ok(())
}

/// Appending a reply to an unreadable thread root returns `M_INVALID_PARAM`.
///
/// The root has a mapping but no stored event. The append stores the reply and
/// its relation row while leaving the thread's indexes empty.
#[tokio::test]
async fn a_thread_reply_to_an_unreadable_root_is_stored_and_returns_its_error() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, creator) = (room_id!("!unreadable:localhost"), user_id!("@creator:localhost"));
	let root = event_id!("$unreadable:localhost");

	invite(services, room, creator, user_id!("@member:localhost")).await?;

	let state_lock = services.state.mutex.lock(room).await;
	let shortroomid = services.short.get_shortroomid(room).await?;
	let count = PduCount::Normal(u64::MAX >> 1);
	let root_id: RawPduId = PduId { shortroomid, count }.into();
	let root_key = root_id.as_bytes();

	services.db["eventid_pduid"].insert(root.as_bytes(), root_key);

	let (pdu, json) =
		build(services, room, creator, threaded(root, "reply"), &state_lock).await?;

	let error = append(services, &pdu, json, &state_lock)
		.await
		.expect_err("the thread's root cannot be read");

	let reply_id = services
		.timeline
		.get_pdu_id(&pdu.event_id)
		.await?;

	let relation = relation(root_id, reply_id);
	let reply_key = reply_id.as_bytes();

	assert_eq!(kind(&error), (StatusCode::BAD_REQUEST, ErrorKind::InvalidParam));
	assert!(readable(services, "pduid_pdu", reply_key), "the reply is stored");
	assert!(readable(services, "tofrom_relation", &relation), "the relation stands");
	assert!(!readable(services, "threadid_userids", root_key), "but no participants");
	assert!(!readable(services, "threadrootid_latestcount", root_key), "nor a listing");
	assert!(!readable(services, "threadactivityid_rootid", reply_key), "nor activity");

	Ok(())
}

/// A threaded message whose admin-command step fails still joins its thread.
///
/// The body is no string, so that step's error is returned, while the root is
/// readable and counts the reply.
#[tokio::test]
async fn a_threaded_message_whose_body_fails_still_joins_its_thread() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, creator) = (room_id!("!body:localhost"), user_id!("@creator:localhost"));

	invite(services, room, creator, user_id!("@member:localhost")).await?;

	let state_lock = services.state.mutex.lock(room).await;
	let root = send(services, room, creator, text("root"), &state_lock).await?;
	let root_id = services.timeline.get_pdu_id(&root).await?;
	let (pdu, json) = build(services, room, creator, threaded(&root, 5), &state_lock).await?;

	let error = append(services, &pdu, json, &state_lock)
		.await
		.expect_err("the body is not a string");

	let reply_id = services
		.timeline
		.get_pdu_id(&pdu.event_id)
		.await?;

	let relation = relation(root_id, reply_id);
	let summary = thread_summary(services, &root).await?;

	assert_eq!(kind(&error), (StatusCode::BAD_REQUEST, ErrorKind::BadJson));
	assert!(
		readable(services, "tofrom_relation", &relation),
		"the reply's relation is stored"
	);

	assert_eq!(
		summary_position(&summary),
		(Some(1), Some(pdu.event_id.as_str())),
		"and the root counts it"
	);

	Ok(())
}

/// An effect's error is returned in preference to the thread's.
///
/// The body is no string and the root is unknown, so both fail.
#[tokio::test]
async fn a_failed_effect_returns_its_error_before_the_threads() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, creator) = (room_id!("!order:localhost"), user_id!("@creator:localhost"));
	let root = event_id!("$unknown:localhost");

	invite(services, room, creator, user_id!("@member:localhost")).await?;

	let state_lock = services.state.mutex.lock(room).await;
	let (pdu, json) = build(services, room, creator, threaded(root, 5), &state_lock).await?;

	let error = append(services, &pdu, json, &state_lock)
		.await
		.expect_err("both the body and the root fail");

	let stored = services.timeline.get_pdu_id(&pdu.event_id).await;

	assert_eq!(kind(&error), (StatusCode::BAD_REQUEST, ErrorKind::BadJson));
	assert!(stored.is_ok(), "the event is stored");

	Ok(())
}

/// An event relating to itself keeps its relation rows, at its own position.
///
/// Its row is not committed when its relations are read, so a lookup would miss
/// it. A reply in its own thread is a relation's child and records no thread.
#[tokio::test]
async fn an_event_relating_to_itself_keeps_its_rows() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, creator) = (room_id!("!itself:localhost"), user_id!("@creator:localhost"));
	let (reply, reference) = (event_id!("$reply:localhost"), event_id!("$reference:localhost"));

	invite(services, room, creator, user_id!("@member:localhost")).await?;

	let state_lock = services.state.mutex.lock(room).await;
	let (pdu, json) = message_with_id(reply, room, creator, &threaded(reply, "reply"))?;

	append(services, &pdu, json, &state_lock).await?;

	let content = reference_message(reference, "itself");
	let (pdu, json) = message_with_id(reference, room, creator, &content)?;
	let ts = u64::from(pdu.origin_server_ts);

	append(services, &pdu, json, &state_lock).await?;

	let reply_id = services.timeline.get_pdu_id(reply).await?;
	let reference_id = services.timeline.get_pdu_id(reference).await?;
	let shortroomid = u64::from_be_bytes(reference_id.shortroomid());
	let count = reference_id.pdu_count();
	let indexed = key(shortroomid, count, Tag::Reference, ts, count);
	let itself = |id| relation(id, id);
	let has = |map, key: &[u8]| readable(services, map, key);

	assert!(has("tofrom_relation", &itself(reply_id)), "the reply relates to itself");
	assert!(!has("threadrootid_latestcount", reply_id.as_bytes()), "but roots no thread");
	assert!(has("tofrom_relation", &itself(reference_id)), "the reference relates to itself");
	assert!(has("relatesto_typed", &indexed), "and is indexed under itself");

	Ok(())
}

/// A relation to an event in another room records no row.
///
/// A reader rebuilds a related event's ID in the target's room, so such a row
/// would never be served, and the append holds only its own room's insert lock.
/// The standalone typed writer and the integrity check's derivation agree.
#[tokio::test]
async fn a_relation_to_another_rooms_event_records_no_row() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let creator = user_id!("@creator:localhost");
	let (here, there) = (room_id!("!here:localhost"), room_id!("!there:localhost"));

	invite(services, here, creator, user_id!("@member:localhost")).await?;
	invite(services, there, creator, user_id!("@member:localhost")).await?;

	let target = {
		let state_lock = services.state.mutex.lock(there).await;

		send(services, there, creator, text("there"), &state_lock).await?
	};

	let target_id = services.timeline.get_pdu_id(&target).await?;
	let state_lock = services.state.mutex.lock(here).await;
	let content = reference_message(&target, "here");
	let reference = send(services, here, creator, content, &state_lock).await?;
	let reference_id = services.timeline.get_pdu_id(&reference).await?;
	let pdu = services.timeline.get_pdu(&reference).await?;
	let ts = u64::from(pdu.origin_server_ts);
	let shortroomid = u64::from_be_bytes(reference_id.shortroomid());
	let child_count = reference_id.pdu_count();
	let indexed = key(shortroomid, target_id.pdu_count(), Tag::Reference, ts, child_count);

	let derived = services
		.pdu_metadata
		.typed_relation_key(reference_id.into(), &pdu)
		.await?;

	services
		.pdu_metadata
		.add_typed_relation(shortroomid, child_count, &target, &pdu, Reference)
		.await;

	assert!(!readable(services, "tofrom_relation", &relation(target_id, reference_id)));
	assert!(
		!readable(services, "relatesto_typed", indexed.as_slice()),
		"nor a typed one, even direct"
	);

	assert!(matches!(derived, Derived::Unindexed), "and the integrity check expects none");

	Ok(())
}

/// A redaction replying in the thread of the root it redacts is counted once.
///
/// A root keeps its summary through its redaction, so the count is the same
/// whichever of the two writes comes first.
#[tokio::test]
async fn a_redaction_replying_in_its_roots_thread_is_counted_once() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, creator) = (room_id!("!redacted:localhost"), user_id!("@creator:localhost"));

	invite(services, room, creator, user_id!("@member:localhost")).await?;

	let state_lock = services.state.mutex.lock(room).await;
	let root = send(services, room, creator, text("root"), &state_lock).await?;

	send(services, room, creator, threaded(&root, "reply"), &state_lock).await?;

	let content = json!({ "redacts": root, "m.relates_to": thread_relation(&root) });
	let redaction = Redaction {
		room,
		sender: creator,
		target: &root,
		content,
	};

	let redaction = redact(services, redaction, &state_lock).await?;
	let summary = thread_summary(services, &root).await?;

	assert_eq!(summary_position(&summary), (Some(2), Some(redaction.as_str())));

	Ok(())
}

/// A redaction leaving only its own reply in a thread restarts its summary and
/// participants.
///
/// The redaction's reply commits before the redacted reply leaves the thread,
/// which therefore never empties. Before, removing the only reply emptied the
/// thread before the redaction joined it, so the participant list must hold
/// only the root's sender and the redaction's, and the rebuilt summary resets
/// `current_user_participated` to `true` and drops any other field.
#[tokio::test]
async fn a_redaction_leaving_only_its_own_reply_restarts_the_participants() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, creator) = (room_id!("!restarted:localhost"), user_id!("@creator:localhost"));
	let member = user_id!("@member:localhost");

	invite(services, room, creator, member).await?;

	let state_lock = services.state.mutex.lock(room).await;
	let join = RoomMemberEventContent::new(MembershipState::Join);
	let join = PduBuilder::state(member.as_str(), &join);

	services
		.timeline
		.build_and_append_pdu(join, member, room, &state_lock)
		.await?;

	let root = send(services, room, creator, text("root"), &state_lock).await?;
	let root_id = services.timeline.get_pdu_id(&root).await?;
	let reply = send(services, room, member, threaded(&root, "reply"), &state_lock).await?;

	store_stale_summary(services, root_id)?;

	let content = json!({ "redacts": reply, "m.relates_to": thread_relation(&root) });
	let redaction = Redaction {
		room,
		sender: creator,
		target: &reply,
		content,
	};

	let redaction = redact(services, redaction, &state_lock).await?;
	let summary = thread_summary(services, &root).await?;
	let participants = services.db["threadid_userids"].get_blocking(&root_id)?;

	assert_eq!(summary_position(&summary), (Some(1), Some(redaction.as_str())));

	assert_eq!(&*participants, creator.as_bytes(), "the redacted reply's sender is gone");
	assert_eq!(summary["current_user_participated"], true, "and the summary is built anew");
	assert!(summary[STALE_FIELD].is_null(), "without the fields the old one held");

	Ok(())
}

/// A redaction relating to a thread's root leaves the latest-reply search its
/// whole limit.
///
/// The redaction's row commits before the redacted latest reply's rewrite, so
/// the search starts below it: with a two-row limit, the reply before the
/// redacted one still becomes the latest.
#[tokio::test]
async fn a_redaction_relating_to_the_root_spends_none_of_the_latest_reply_search() -> Result {
	let config = Figment::new().merge(("rooms.redaction.thread_latest_reply_search_limit", 2));

	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, creator) = (room_id!("!search:localhost"), user_id!("@creator:localhost"));

	invite(services, room, creator, user_id!("@member:localhost")).await?;

	let state_lock = services.state.mutex.lock(room).await;
	let root = send(services, room, creator, text("root"), &state_lock).await?;
	let earlier = send(services, room, creator, threaded(&root, "earlier"), &state_lock).await?;
	let latest = send(services, room, creator, threaded(&root, "latest"), &state_lock).await?;
	let content = json!({
		"redacts": latest,
		"m.relates_to": { "m.in_reply_to": { "event_id": root } },
	});

	let redaction = Redaction {
		room,
		sender: creator,
		target: &latest,
		content,
	};

	redact(services, redaction, &state_lock).await?;

	let summary = thread_summary(services, &root).await?;

	assert_eq!(
		summary_position(&summary),
		(Some(1), Some(earlier.as_str())),
		"the reply before the redacted one is the latest"
	);

	Ok(())
}

impl<Rows> Wake for RowsAtWrite<Rows>
where
	Rows: Fn(&Services, RawPduId) -> bool + Send + Sync + 'static,
{
	fn wake(self: Arc<Self>) { self.wake_by_ref(); }

	fn wake_by_ref(self: &Arc<Self>) {
		let Self { services, event, rows, .. } = &**self;
		let readable = services.db["eventid_pduid"]
			.get_blocking(event.as_bytes())
			.map(|id| RawPduId::from(&*id))
			.is_ok_and(|id| rows(services, id));

		self.readable.set(readable).ok();
	}
}

fn text(body: &str) -> Value { json!({ "msgtype": "m.text", "body": body }) }

fn threaded<Body: Serialize>(root: &EventId, body: Body) -> Value {
	json!({ "msgtype": "m.text", "body": body, "m.relates_to": thread_relation(root) })
}

fn thread_relation(root: &EventId) -> ThreadRelation<'_> {
	ThreadRelation { rel_type: "m.thread", event_id: root }
}

async fn build(
	services: &Services,
	room: &RoomId,
	sender: &UserId,
	content: Value,
	state_lock: &RoomMutexGuard,
) -> Result<(PduEvent, CanonicalJsonObject)> {
	let builder = PduBuilder {
		content: Raw::new(&from_value(content)?)?,
		..PduBuilder::default()
	};

	services
		.timeline
		.build_pdu(builder, sender, room, state_lock)
		.await
}

/// Encodes the `tofrom_relation` key of the event at `from` relating to the one
/// at `to`.
///
/// The target's count leads, as the index stores it.
fn relation(to: RawPduId, from: RawPduId) -> [u8; 16] {
	let (to, from) = (to.pdu_count().into_unsigned(), from.pdu_count().into_unsigned());
	let key = (u128::from(to) << 64) | u128::from(from);

	key.to_be_bytes()
}

/// Whether the root at `root_id`, as stored, names `reply` as its latest.
///
/// A failed read or decode yields false, which the probe reports as a write
/// not yet visible.
fn names_latest(services: &Services, root_id: RawPduId, reply: &EventId) -> bool {
	let latest = |root: Value| {
		root["unsigned"]["m.relations"]["m.thread"]["latest_event"]["event_id"] == reply.as_str()
	};

	services.db["pduid_pdu"]
		.get_blocking(&root_id)
		.ok()
		.and_then(|root| from_slice(&root).ok())
		.is_some_and(latest)
}

fn rows_at_write<Rows>(services: &Arc<Services>, event: &EventId, rows: Rows) -> Probe<Rows> {
	Arc::new(RowsAtWrite {
		services: services.clone(),
		event: event.to_owned(),
		rows,
		readable: OnceLock::new(),
	})
}

/// Builds a probe that checks the event's mapping when woken, by the first
/// notification for a relation key.
///
/// A missing mapping exposes a relation written ahead of its event.
fn mapped_at_write(services: &Arc<Services>, event: &EventId) -> Probe<Mapped> {
	rows_at_write(services, event, |_, _| true)
}

/// Polls `watcher` once with `probe` as its waker, which must find it pending.
///
/// Registered before the append starts, the probe runs at the first notification
/// of the write it watches, while that write is the newest.
fn arm_watcher<Watch, Probe>(watcher: Pin<&mut Watch>, probe: &Arc<Probe>)
where
	Watch: Future,
	Probe: Wake + Send + Sync + 'static,
{
	assert!(
		poll_once(watcher, &Waker::from(probe.clone())).is_pending(),
		"the watcher is armed"
	);
}

async fn append(
	services: &Services,
	pdu: &PduEvent,
	json: CanonicalJsonObject,
	state_lock: &RoomMutexGuard,
) -> Result<RawPduId> {
	services
		.timeline
		.append_pdu(pdu, json, once(pdu.event_id.as_ref()), None, state_lock)
		.await
}

fn summary_position(summary: &Value) -> (Option<u64>, Option<&str>) {
	(summary["count"].as_u64(), summary["latest_event"]["event_id"].as_str())
}

fn reference_message(target: &EventId, body: &str) -> Value {
	json!({
		"msgtype": "m.text",
		"body": body,
		"m.relates_to": { "rel_type": "m.reference", "event_id": target },
	})
}

fn edit(target: &EventId) -> Value {
	json!({
		"body": "* text",
		"m.new_content": { "msgtype": "m.text", "body": "text" },
		"m.relates_to": { "rel_type": "m.replace", "event_id": target },
	})
}

/// Builds a message whose event ID the caller supplies.
///
/// A hashed ID derives from the event's content, so a test choosing the ID lets
/// the content name the event itself.
fn message_with_id(
	event_id: &EventId,
	room: &RoomId,
	sender: &UserId,
	content: &Value,
) -> Result<(PduEvent, CanonicalJsonObject)> {
	let event = pdu_json(event_id, room, sender, "m.room.message", content);

	Ok((from_value(event.clone())?, from_value(event)?))
}

fn readable(services: &Services, map: &str, key: &[u8]) -> bool {
	services.db[map].exists_blocking(key).is_ok()
}

fn kind(error: &Error) -> (StatusCode, ErrorKind) { (error.status_code(), error.kind()) }

fn store_stale_summary(services: &Services, root_id: RawPduId) -> Result {
	let events = &services.db["pduid_pdu"];
	let row = events.get_blocking(&root_id)?;
	let root = with_stale_summary(from_slice(&row)?);

	events.insert(root_id.as_bytes(), to_vec(&root)?);

	Ok(())
}

fn with_stale_summary(mut root: Value) -> Value {
	let thread = &mut root["unsigned"]["m.relations"]["m.thread"];

	thread["current_user_participated"] = false.into();
	thread[STALE_FIELD] = true.into();
	root
}
