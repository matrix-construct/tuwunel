//! Checks that an event's relations commit with its row.
//!
//! When the event's mapping first notifies, a test reads the relation rows at
//! the mapped position. When a relation row first notifies, the test reads the
//! mapping, which catches an early write of that row.

use std::pin::pin;

use futures::StreamExt;
use http::StatusCode;
use ruma::{
	CanonicalJsonObject, EventId, RoomId, UserId,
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
use serde_json::{Value, from_slice, from_value, json, to_vec};
use tuwunel_core::{
	Result,
	config::Figment,
	utils::{future::pending_after, stream::TryIgnore},
};
use tuwunel_database::Json;
use tuwunel_matrix::pdu::{PduBuilder, PduCount, PduEvent, PduId, RawPduId};

use super::{
	RoomMutexGuard,
	at_write::{
		PARKED, append, arm_watcher, kind, mapped_at_write, message_with_id, readable,
		rows_at_write, text, thread_relation, threaded,
	},
	thread_summary,
};
use crate::{
	Services,
	rooms::pdu_metadata::typed_relations::{Derived, Tag, key},
	test_utils::{Redaction, damage_root, fixture, invite, redact, send},
};

/// A field no recording writes, which a thread's restart drops.
const STALE_FIELD: &str = "io.tuwunel.test.stale";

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
async fn a_custom_relation_commits_with_its_row() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, creator) = (room_id!("!custom:localhost"), user_id!("@creator:localhost"));

	invite(services, room, creator, user_id!("@member:localhost")).await?;

	let state_lock = services.state.mutex.lock(room).await;
	let target = send(services, room, creator, text("text"), &state_lock).await?;
	let target_id = services.timeline.get_pdu_id(&target).await?;
	let custom = json!({
		"msgtype": "m.text",
		"body": "custom",
		"m.relates_to": { "rel_type": "org.example.custom", "event_id": target },
	});

	let (pdu, json) = build(services, room, creator, custom, &state_lock).await?;
	let rows = move |services: &Services, child_id| {
		readable(services, "tofrom_relation", &relation(target_id, child_id))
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

/// Only an `m.relates_to` with both a `rel_type` and an `event_id` relates its
/// event to another.
///
/// A plain reply writes no row, and a custom relation that also carries a reply
/// fallback writes one, under its parent and not under the event it answers.
#[tokio::test]
async fn a_relation_without_both_required_properties_records_no_row() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, creator) = (room_id!("!required:localhost"), user_id!("@creator:localhost"));

	invite(services, room, creator, user_id!("@member:localhost")).await?;

	let state_lock = services.state.mutex.lock(room).await;
	let parent = send(services, room, creator, text("parent"), &state_lock).await?;
	let answered = send(services, room, creator, text("answered"), &state_lock).await?;
	let parent_id = services.timeline.get_pdu_id(&parent).await?;
	let answered_id = services.timeline.get_pdu_id(&answered).await?;
	let in_reply_to = json!({ "event_id": answered });
	let with_fallback = json!({
		"event_id": parent,
		"rel_type": "org.example.custom",
		"m.in_reply_to": in_reply_to,
	});

	for (relates_to, related) in [
		(json!({ "m.in_reply_to": in_reply_to }), false),
		(json!({ "event_id": parent }), false),
		(json!({ "event_id": parent, "rel_type": null }), false),
		(json!({ "event_id": parent, "rel_type": 1 }), false),
		(json!([parent, "org.example.custom"]), false),
		(json!(["org.example.custom", parent]), false),
		(json!({ "rel_type": "org.example.custom", "m.in_reply_to": in_reply_to }), false),
		(json!({ "event_id": parent, "rel_type": "org.example.custom" }), true),
		(with_fallback, true),
	] {
		let content = json!({
			"msgtype": "m.text",
			"body": "child",
			"m.relates_to": relates_to,
		});

		let child = send(services, room, creator, content, &state_lock).await?;
		let child_id = services.timeline.get_pdu_id(&child).await?;
		let recorded = |to| readable(services, "tofrom_relation", &relation(to, child_id));

		assert_eq!(recorded(parent_id), related, "under the parent: {relates_to}");
		assert!(!recorded(answered_id), "under the answered event: {relates_to}");
	}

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

	assert!(pending_after(PARKED, &mut appending).await, "the reply waits for the lock");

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

	assert!(pending_after(PARKED, &mut purging).await, "the purge waits for the lock");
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
	let root_id = damage_root(services, room, root).await?;
	let root_key = root_id.as_bytes();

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

/// A thread reply to a root this server does not hold is stored outside any
/// thread.
///
/// The root's mapping is absent, so no position exists to record a relation or
/// a thread under.
#[tokio::test]
async fn a_thread_reply_to_an_unknown_root_is_stored_outside_any_thread() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, creator) = (room_id!("!unknown:localhost"), user_id!("@creator:localhost"));
	let root = event_id!("$unknown:localhost");

	invite(services, room, creator, user_id!("@member:localhost")).await?;

	let state_lock = services.state.mutex.lock(room).await;
	let (_, reply_id) =
		reply(services, room, creator, threaded(root, "reply"), &state_lock).await?;

	let rows = async |map: &str| {
		services.db[map]
			.raw_keys()
			.ignore_err()
			.count()
			.await
	};

	assert!(readable(services, "pduid_pdu", reply_id.as_bytes()), "the reply is stored");
	assert_eq!(rows("tofrom_relation").await, 0, "with no relation");
	assert_eq!(rows("threadid_userids").await, 0, "nor participants");
	assert_eq!(rows("threadrootid_latestcount").await, 0, "nor a listing");
	assert_eq!(rows("threadactivityid_rootid").await, 0, "nor activity");

	Ok(())
}

async fn reply(
	services: &Services,
	room: &RoomId,
	sender: &UserId,
	content: Value,
	state_lock: &RoomMutexGuard,
) -> Result<(PduEvent, RawPduId)> {
	let (pdu, json) = build(services, room, sender, content, state_lock).await?;

	append(services, &pdu, json, state_lock).await?;

	let reply_id = services
		.timeline
		.get_pdu_id(&pdu.event_id)
		.await?;

	Ok((pdu, reply_id))
}

/// A threaded message whose body is no string is stored and joins its thread.
///
/// It can hold no admin command, so that step passes it over.
#[tokio::test]
async fn a_threaded_message_with_a_numeric_body_joins_its_thread() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, creator) = (room_id!("!body:localhost"), user_id!("@creator:localhost"));

	invite(services, room, creator, user_id!("@member:localhost")).await?;

	let state_lock = services.state.mutex.lock(room).await;
	let root = send(services, room, creator, text("root"), &state_lock).await?;
	let root_id = services.timeline.get_pdu_id(&root).await?;
	let (pdu, reply_id) = reply(services, room, creator, threaded(&root, 5), &state_lock).await?;

	let relation = relation(root_id, reply_id);
	let summary = thread_summary(services, &root).await?;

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
		"m.relates_to": { "rel_type": "m.reference", "event_id": root },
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

pub(super) async fn build(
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

fn summary_position(summary: &Value) -> (Option<u64>, Option<&str>) {
	(summary["count"].as_u64(), summary["latest_event"]["event_id"].as_str())
}

pub(super) fn reference_message(target: &EventId, body: &str) -> Value {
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
