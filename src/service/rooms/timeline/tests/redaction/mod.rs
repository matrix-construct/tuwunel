//! Checks that a redaction's writes to the event it redacts commit with the
//! redaction's own row.
//!
//! When the redaction's mapping first notifies, a test reads what it wrote to
//! its target. When the target's row first notifies, the test reads the
//! mapping, which catches a rewrite committed in a write of its own.

use std::{iter::once, pin::pin};

use ruma::{
	CanonicalJsonObject, EventId, RoomId, UserId,
	api::error::ErrorKind,
	event_id,
	events::{
		StateEventType, TimelineEventType,
		room::member::{MembershipState, RoomMemberEventContent},
	},
	room_id,
	serde::Raw,
};
use serde_json::{Value, from_slice, from_value, json, to_value, to_vec};
use tuwunel_core::{
	Result,
	config::Figment,
	utils::{future::pending_after, time::now},
};
use tuwunel_database::{Deserialized, SEP, serialize_to_vec};
use tuwunel_matrix::pdu::{PduBuilder, PduEvent, RawPduId};

use super::{
	RoomMutexGuard,
	at_write::{
		PARKED, append, arm_watcher, assert_mapped, kind, mapped_at_write, mapping_probes,
		message_with_id, readable, rows_at_write, text, threaded,
	},
	thread_summary,
};
use crate::{
	Services,
	rooms::{
		obligations::key::{encode, tag},
		pdu_metadata::typed_relations::{Tag, key},
	},
	test_utils::{Redaction, alice, bob, damage_root, fixture, invite, pdu_json, redact, send},
};

mod unreadable;

/// A repeated redaction must preserve the state the first one left.
///
/// The state is the target's retained original body, the member's thread count
/// and the root's summary.
type Settled = (Option<String>, u64, (Option<u64>, Option<String>));

struct Redacts<'a> {
	target: &'a EventId,
	content: Value,
}

/// A redaction's writes to an accepted target commit with its row.
///
/// The target, a reference mentioning a member, is retained, indexed and
/// counted for the member, beside the root it references. When the
/// redaction's mapping first notifies, the target's row is already rewritten,
/// its original stored, its typed and search rows gone, the member's record
/// and count refunded and its adoption record staged.
///
/// On their first notification, watchers on the target's rewrite and on each
/// other row the redaction writes can already read the redaction's mapping.
#[tokio::test]
async fn a_redaction_commits_its_writes_to_its_target_with_its_row() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, alice, bob) = (room_id!("!commit:localhost"), alice(), bob());

	joined(services, room).await?;

	let state_lock = services.state.mutex.lock(room).await;
	let root = send(services, room, alice, text("root"), &state_lock).await?;
	let content = json!({
		"msgtype": "m.text",
		"body": "zebra",
		"m.mentions": { "user_ids": [bob] },
		"m.relates_to": { "rel_type": "m.reference", "event_id": root },
	});

	let target = send(services, room, alice, content, &state_lock).await?;
	let (root_id, target_id) = (pdu_id(services, &root).await?, pdu_id(services, &target).await?);
	let ts: u64 = services
		.timeline
		.get_pdu(&target)
		.await?
		.origin_server_ts
		.into();

	let shortroomid = u64::from_be_bytes(target_id.shortroomid());
	let typed = key(shortroomid, root_id.pdu_count(), Tag::Reference, ts, target_id.pdu_count());
	let record = serialize_to_vec((bob, target_id.pdu_count().into_unsigned()))?;
	let counter = serialize_to_vec((bob, room))?;
	let token = token(target_id, "zebra");
	let adoption = encode(&target_id, tag::ADOPT_REPLIES);

	// Indexed as the search runner would, which runs after the target's write.
	services.db["tokenids"].insert(&token, []);

	assert!(
		readable(services, "relatesto_typed", typed.as_slice()),
		"the target's typed row"
	);

	assert!(readable(services, "useridcount_notification", &record), "its record");
	assert!(readable(services, "tokenids", &token), "its search row");
	assert_eq!(count(services, &counter), 2, "and the member's count, the root's with it");

	// Planted as a sticky event's would be, for its delete to be seen.
	services.db["pduid_stickyuntil"].raw_put(target_id, 0_u64);

	let (redaction, json) = redaction_of(services, room, alice, &target, &state_lock).await?;
	let written: [(&str, Vec<u8>); 8] = [
		("eventid_originalpdu", target.as_bytes().to_vec()),
		("timeredacted_eventid", Vec::new()),
		("relatesto_typed", typed.to_vec()),
		("useridcount_notification", record.clone()),
		("userroomid_notificationcount", counter.clone()),
		("tokenids", token.clone()),
		("roomeffectpdu_obligation", adoption.to_vec()),
		("pduid_stickyuntil", target_id.as_bytes().to_vec()),
	];

	let original = target.clone();
	let since = now().as_secs();
	let rows = move |services: &Services, _: RawPduId| {
		redacted(services, target_id)
			&& readable(services, "eventid_originalpdu", original.as_bytes())
			&& expires(services, &original, since)
			&& !readable(services, "relatesto_typed", typed.as_slice())
			&& !readable(services, "useridcount_notification", &record)
			&& count(services, &counter) == 1
			&& !readable(services, "tokenids", &token)
			&& readable(services, "roomeffectpdu_obligation", &adoption)
			&& !readable(services, "pduid_stickyuntil", target_id.as_bytes())
	};

	let rows_at_mapping = rows_at_write(services, &redaction.event_id, rows);
	let mapping_at_rewrite = mapped_at_write(services, &redaction.event_id);
	let mapping_watcher =
		pin!(services.db["eventid_pduid"].watch_raw_prefix_once(&redaction.event_id));

	let rewrite_watcher = pin!(services.db["pduid_pdu"].watch_raw_prefix_once(target_id));

	arm_watcher(mapping_watcher, &rows_at_mapping);
	arm_watcher(rewrite_watcher, &mapping_at_rewrite);

	let (mappings_at_rows, armed) = mapping_probes(services, &redaction.event_id, &written);

	append(services, &redaction, json, &state_lock).await?;
	drop(armed);

	assert_eq!(rows_at_mapping.readable.get(), Some(&true), "its writes with its mapping");
	assert_eq!(mapping_at_rewrite.readable.get(), Some(&true), "its mapping with the rewrite");
	assert_mapped(&written, &mappings_at_rows);

	Ok(())
}

/// Redacting the thread's latest reply, highlighted for a member, makes the
/// reply before it the latest and refunds the latest's share of the member's
/// thread counts, in the redaction's write.
///
/// In a room of two, every message notifies the other member, so the earlier
/// reply keeps its notification.
#[tokio::test]
async fn a_redacted_highlighted_latest_reply_hands_the_thread_to_the_one_before() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, alice, bob) = (room_id!("!latest:localhost"), alice(), bob());

	joined(services, room).await?;

	let state_lock = services.state.mutex.lock(room).await;
	let root = send(services, room, alice, text("root"), &state_lock).await?;
	let earlier = send(services, room, alice, threaded(&root, "earlier"), &state_lock).await?;
	let mention = json!({
		"msgtype": "m.text",
		"body": "latest",
		"m.mentions": { "user_ids": [bob] },
		"m.relates_to": { "rel_type": "m.thread", "event_id": root },
	});

	let latest = send(services, room, alice, mention, &state_lock).await?;
	let thread = serialize_to_vec((bob, room, &root))?;

	assert_eq!(thread_position(services, &root).await?, (Some(2), Some(latest.to_string())));
	assert_eq!(count(services, &thread), 2, "the member's thread notifications");
	assert_eq!(highlights(services, &thread), 1, "and highlight");

	let (redaction, json) = redaction_of(services, room, alice, &latest, &state_lock).await?;
	let root_id = pdu_id(services, &root).await?;
	let written: [(&str, Vec<u8>); 3] = [
		("pduid_pdu", root_id.as_bytes().to_vec()),
		("userroomid_notificationcount", thread.clone()),
		("userroomid_highlightcount", thread.clone()),
	];

	let expected = earlier.clone();
	let rows = move |services: &Services, _: RawPduId| {
		count(services, &thread) == 1
			&& highlights(services, &thread) == 0
			&& names_latest(services, root_id, &expected)
	};

	let rows_at_mapping = rows_at_write(services, &redaction.event_id, rows);
	let mapping_watcher =
		pin!(services.db["eventid_pduid"].watch_raw_prefix_once(&redaction.event_id));

	arm_watcher(mapping_watcher, &rows_at_mapping);

	let (mappings_at_rows, armed) = mapping_probes(services, &redaction.event_id, &written);

	append(services, &redaction, json, &state_lock).await?;
	drop(armed);

	assert_eq!(rows_at_mapping.readable.get(), Some(&true), "all in the redaction's write");
	assert_mapped(&written, &mappings_at_rows);
	assert_eq!(thread_position(services, &root).await?, (Some(1), Some(earlier.to_string())));

	Ok(())
}

/// A redaction of an unknown event writes its mapping, withheld marker and
/// pending row together.
///
/// The marker refuses the event's promotion should it arrive later as a
/// withheld sticky event, and the pending row applies the redaction should it
/// be placed. The marker's first notification finds the redaction's mapping.
#[tokio::test]
async fn a_redaction_of_an_unknown_event_marks_it_with_its_row() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, alice) = (room_id!("!unknown:localhost"), alice());
	let unknown = event_id!("$unknown:localhost");

	joined(services, room).await?;

	let state_lock = services.state.mutex.lock(room).await;
	let shortroomid = services.short.get_shortroomid(room).await?;
	let marker = serialize_to_vec((shortroomid, unknown, 1_u8))?;
	let (redaction, json) = redaction_of(services, room, alice, unknown, &state_lock).await?;
	let pending = serialize_to_vec((room, unknown, &redaction.event_id))?;
	let expected = marker.clone();
	let rows = move |services: &Services, _: RawPduId| {
		readable(services, "roomid_softfailedsticky", &expected)
			&& readable(services, "pendingredactions", &pending)
	};

	let rows_at_mapping = rows_at_write(services, &redaction.event_id, rows);
	let mapping_at_marker = mapped_at_write(services, &redaction.event_id);
	let mapping_watcher =
		pin!(services.db["eventid_pduid"].watch_raw_prefix_once(&redaction.event_id));

	let marker_watcher =
		pin!(services.db["roomid_softfailedsticky"].watch_raw_prefix_once(&marker));

	arm_watcher(mapping_watcher, &rows_at_mapping);
	arm_watcher(marker_watcher, &mapping_at_marker);
	append(services, &redaction, json, &state_lock).await?;

	let mut withheld = pdu_json(unknown, room, alice, "m.room.message", &text("sticky"));

	withheld["msc4354_sticky"] = json!({ "duration_ms": 60_000 });

	let withheld: PduEvent = from_value(withheld)?;

	assert_eq!(
		rows_at_mapping.readable.get(),
		Some(&true),
		"the marker and the pending row with its mapping"
	);

	assert_eq!(mapping_at_marker.readable.get(), Some(&true), "its mapping with the marker");
	assert!(
		services
			.sticky
			.promotion_refused(room, &withheld)
			.await,
		"refusing promotion"
	);

	Ok(())
}

/// A second redaction of an event leaves what the first left: the unredacted
/// original retained, the counts and the thread's count refunded once, and no
/// second adoption record.
///
/// In a room of two, the kept reply notifies the member too.
#[tokio::test]
async fn a_repeated_redaction_changes_nothing_the_first_settled() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, alice, bob) = (room_id!("!repeat:localhost"), alice(), bob());

	joined(services, room).await?;

	let state_lock = services.state.mutex.lock(room).await;
	let root = send(services, room, alice, text("root"), &state_lock).await?;

	send(services, room, alice, threaded(&root, "kept"), &state_lock).await?;

	let mention = json!({
		"msgtype": "m.text",
		"body": "repeated",
		"m.mentions": { "user_ids": [bob] },
		"m.relates_to": { "rel_type": "m.thread", "event_id": root },
	});

	let target = send(services, room, alice, mention, &state_lock).await?;
	let target_id = pdu_id(services, &target).await?;
	let thread = serialize_to_vec((bob, room, &root))?;
	let adoption = encode(&target_id, tag::ADOPT_REPLIES);

	assert_eq!(count(services, &thread), 2, "both replies counted");

	redact(services, redaction(room, alice, &target), &state_lock).await?;

	let after_first = settled(services, &target, &thread, &root).await?;

	redact(services, redaction(room, alice, &target), &state_lock).await?;

	let after_second = settled(services, &target, &thread, &root).await?;

	assert_eq!(after_first.0.as_deref(), Some("repeated"), "the original is the unredacted one");
	assert_eq!(after_first.1, 1, "the reply's count refunded");
	assert_eq!(after_first.2.0, Some(1), "and the thread's");
	assert_eq!(after_second, after_first, "the second redaction changes none of it");
	assert!(!readable(services, "roomeffectpdu_obligation", &adoption), "nor seeds a record");

	Ok(())
}

/// A second redaction never saves the redacted event as its own original.
///
/// The original the first redaction saved is gone, as after its retention
/// period, so nothing stored would stop the second one from saving.
#[tokio::test]
#[tracing::instrument(level = "debug", skip_all)]
async fn a_redacted_event_is_never_kept_as_its_own_original() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, alice) = (room_id!("!expired:localhost"), alice());

	joined(services, room).await?;

	let state_lock = services.state.mutex.lock(room).await;
	let target = send(services, room, alice, text("expired"), &state_lock).await?;
	let kept = || readable(services, "eventid_originalpdu", target.as_bytes());

	redact(services, redaction(room, alice, &target), &state_lock).await?;

	assert!(kept(), "the first redaction saves the original");

	services.retention.purge_original(&target);

	assert!(!kept(), "which is then gone");

	redact(services, redaction(room, alice, &target), &state_lock).await?;

	assert!(!kept(), "the second redaction saved the redacted event");

	Ok(())
}

/// A redaction deletes an outlier copy left beside its accepted target.
///
/// The copy holds the content as it was, and with the target's mapping on disk
/// alone a read would find the copy first.
#[tokio::test]
async fn a_redaction_deletes_its_targets_leftover_outlier() -> Result {
	let config = Figment::new()
		.merge(("cache.eventid_pdu_capacity", 0))
		.merge(("rocksdb.cache_capacity_mb", 0.0));

	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, alice) = (room_id!("!leftover:localhost"), alice());

	joined(services, room).await?;

	let state_lock = services.state.mutex.lock(room).await;
	let target = send(services, room, alice, text("secret"), &state_lock).await?;
	let original = services.timeline.get_pdu_json(&target).await?;

	services
		.timeline
		.add_pdu_outlier(&target, &original);

	redact(services, redaction(room, alice, &target), &state_lock).await?;

	services.db["eventid_pduid"].sort()?;

	let served = services.timeline.get_pdu_json(&target).await?;
	let served = to_value(served)?;

	assert!(!readable(services, "eventid_outlierpdu", target.as_bytes()), "the copy is kept");
	assert_eq!(served["content"], json!({}), "the original is served");

	Ok(())
}

/// With retention off, a redaction keeps no original and no expiry row.
///
/// It still rewrites and deindexes its target as with retention on.
#[tokio::test]
async fn a_redaction_without_retention_writes_no_original() -> Result {
	let config = Figment::new().merge(("rooms.redaction.save_unredacted_events", false));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, alice) = (room_id!("!unretained:localhost"), alice());

	joined(services, room).await?;

	let state_lock = services.state.mutex.lock(room).await;
	let target = send(services, room, alice, text("zebra"), &state_lock).await?;
	let target_id = pdu_id(services, &target).await?;
	let token = token(target_id, "zebra");
	let since = now().as_secs();

	// Indexed as the search runner would, which runs after the target's write.
	services.db["tokenids"].insert(&token, []);
	redact(services, redaction(room, alice, &target), &state_lock).await?;

	assert!(redacted(services, target_id), "the target is rewritten");
	assert!(!readable(services, "tokenids", &token), "and deindexed");
	assert!(
		!readable(services, "eventid_originalpdu", target.as_bytes()),
		"with no original"
	);

	assert!(!expires(services, &target, since), "nor an expiry");

	Ok(())
}

/// A redaction naming its own event ID redacts nothing.
///
/// An origin choosing event IDs can make one; it keeps its reason and marks
/// nothing.
#[tokio::test]
async fn a_redaction_naming_itself_redacts_nothing() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, alice) = (room_id!("!itself:localhost"), alice());
	let itself = event_id!("$itself:localhost");

	joined(services, room).await?;

	let state_lock = services.state.mutex.lock(room).await;
	let shortroomid = services.short.get_shortroomid(room).await?;
	let content = json!({ "redacts": itself, "reason": "mine" });
	let event = pdu_json(itself, room, alice, "m.room.redaction", &content);
	let (pdu, json): (PduEvent, CanonicalJsonObject) =
		(from_value(event.clone())?, from_value(event)?);

	append(services, &pdu, json, &state_lock).await?;

	let stored = stored(services, pdu_id(services, itself).await?)?;
	let marker = serialize_to_vec((shortroomid, itself, 1_u8))?;

	assert_eq!(stored["content"]["reason"], "mine", "the redaction keeps its reason");
	assert!(!readable(services, "roomid_softfailedsticky", &marker), "and marks nothing");

	Ok(())
}

/// A redacted reply that names itself as its thread root ends redacted, with
/// no summary.
///
/// Its rewritten root row shares its own row's key and is staged before it, so
/// the target's row wins.
#[tokio::test]
async fn a_redacted_self_rooted_reply_ends_redacted() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, alice) = (room_id!("!looped:localhost"), alice());
	let looped = event_id!("$looped:localhost");

	joined(services, room).await?;

	let state_lock = services.state.mutex.lock(room).await;
	let (pdu, json) = message_with_id(looped, room, alice, &threaded(looped, "looped"))?;
	let looped_id = append(services, &pdu, json, &state_lock).await?;

	store_summary(services, looped_id, looped)?;
	redact(services, redaction(room, alice, looped), &state_lock).await?;

	let stored = stored(services, looped_id)?;

	assert_eq!(stored["content"], json!({}), "the target's own row wins");
	assert!(stored["unsigned"].get("m.relations").is_none(), "with no summary");

	Ok(())
}

/// A redaction its sender may not apply is stored and returns its error.
///
/// Its target's row stays unchanged and no original is retained.
#[tokio::test]
async fn an_ineligible_redaction_is_stored_and_writes_nothing() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, alice) = (room_id!("!create:localhost"), alice());

	joined(services, room).await?;

	let state_lock = services.state.mutex.lock(room).await;
	let create = services
		.state_accessor
		.room_state_get(room, &StateEventType::RoomCreate, "")
		.await?;

	let create_id = pdu_id(services, &create.event_id).await?;
	let before = stored(services, create_id)?;
	let (redaction, json) =
		redaction_of(services, room, alice, &create.event_id, &state_lock).await?;

	let error = append(services, &redaction, json, &state_lock)
		.await
		.expect_err("redacting the create event is refused");

	assert_eq!(kind(&error).1, ErrorKind::forbidden(), "with its error");
	assert!(
		pdu_id(services, &redaction.event_id)
			.await
			.is_ok(),
		"once stored"
	);

	assert_eq!(stored(services, create_id)?, before, "leaving its target as it was");
	assert!(
		!readable(services, "eventid_originalpdu", create.event_id.as_bytes()),
		"and retaining nothing"
	);

	Ok(())
}

/// Redacting a target whose row lacks its type returns an error.
///
/// The redaction event is stored, and the redaction algorithm's check of the
/// target precedes every staged target write, so the target's row stays as it
/// was and no original or expiry row is written.
#[tokio::test]
async fn a_redaction_its_target_rejects_writes_nothing_to_it() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, alice) = (room_id!("!rejected:localhost"), alice());

	joined(services, room).await?;

	let state_lock = services.state.mutex.lock(room).await;
	let target = send(services, room, alice, text("untyped"), &state_lock).await?;
	let target_id = pdu_id(services, &target).await?;
	let mut row = stored(services, target_id)?;

	// A later event, so the redaction's build reads no untyped parent.
	send(services, room, alice, text("after"), &state_lock).await?;

	// Normal event recording always supplies a type.
	if let Some(row) = row.as_object_mut() {
		row.remove("type");
	}

	services.db["pduid_pdu"].insert(target_id.as_bytes(), to_vec(&row)?);

	let since = now().as_secs();
	let (redaction, json) = redaction_of(services, room, alice, &target, &state_lock).await?;

	append(services, &redaction, json, &state_lock)
		.await
		.expect_err("the redaction algorithm rejects the target");

	assert!(
		pdu_id(services, &redaction.event_id)
			.await
			.is_ok(),
		"the redaction is stored"
	);

	assert_eq!(stored(services, target_id)?, row, "its target's row as it was");
	assert!(
		!readable(services, "eventid_originalpdu", target.as_bytes()),
		"with no original"
	);

	assert!(!expires(services, &target, since), "nor an expiry");

	Ok(())
}

/// An ineligible redaction that also replies in an unreadable thread returns the
/// redaction's error.
///
/// The append returns an effect's error first, then the redaction's, then the
/// thread's, which it logs.
#[tokio::test]
async fn an_ineligible_redaction_in_an_unreadable_thread_returns_its_own_error() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, alice) = (room_id!("!order:localhost"), alice());
	let root = event_id!("$damaged:localhost");

	joined(services, room).await?;

	let state_lock = services.state.mutex.lock(room).await;
	let create = services
		.state_accessor
		.room_state_get(room, &StateEventType::RoomCreate, "")
		.await?;

	damage_root(services, room, root).await?;

	let content = json!({
		"redacts": create.event_id,
		"m.relates_to": { "rel_type": "m.thread", "event_id": root },
	});

	let (redaction, json) = redaction_with(
		services,
		room,
		alice,
		Redacts { target: &create.event_id, content },
		&state_lock,
	)
	.await?;

	let error = append(services, &redaction, json, &state_lock)
		.await
		.expect_err("both the redaction and its thread fail");

	assert_eq!(
		kind(&error).1,
		ErrorKind::forbidden(),
		"the redaction's error, not the thread's"
	);

	Ok(())
}

/// A redaction replying in the thread of the root it redacts keeps its reply in
/// the root's summary.
///
/// The redaction's own thread recording rewrites the root in its write, and
/// the redaction reads the root through that write, so the redacted root keeps
/// the summary the reply gave it. A read from the database would miss that
/// summary, and the redacted row, staged last, would erase it.
#[tokio::test]
async fn a_redaction_replying_to_the_root_it_redacts_keeps_its_reply() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, alice) = (room_id!("!own_root:localhost"), alice());

	joined(services, room).await?;

	let state_lock = services.state.mutex.lock(room).await;
	let root = send(services, room, alice, text("root"), &state_lock).await?;
	let content = json!({
		"redacts": root,
		"m.relates_to": { "rel_type": "m.thread", "event_id": root },
	});

	let (redaction, json) =
		redaction_with(services, room, alice, Redacts { target: &root, content }, &state_lock)
			.await?;

	append(services, &redaction, json, &state_lock).await?;

	assert!(redacted(services, pdu_id(services, &root).await?), "the root is redacted");
	assert_eq!(
		thread_position(services, &root).await?,
		(Some(1), Some(redaction.event_id.to_string())),
		"with the redaction's reply in its summary"
	);

	Ok(())
}

/// A redaction replying in the thread of the reply it redacts takes the reply's
/// place in the root's summary.
///
/// The redaction's own thread recording rewrites the root in its write, and
/// the redaction reads the root through that write, so the root counts the
/// redaction and names it latest once the redacted reply comes off. A read
/// from the database would take the reply off a count that lacks the
/// redaction.
#[tokio::test]
async fn a_redaction_replying_in_its_targets_thread_takes_its_place() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, alice) = (room_id!("!own_reply:localhost"), alice());

	joined(services, room).await?;

	let state_lock = services.state.mutex.lock(room).await;
	let root = send(services, room, alice, text("root"), &state_lock).await?;
	let target = send(services, room, alice, threaded(&root, "reply"), &state_lock).await?;

	assert_eq!(thread_position(services, &root).await?, (Some(1), Some(target.to_string())));

	let content = json!({
		"redacts": target,
		"m.relates_to": { "rel_type": "m.thread", "event_id": root },
	});

	let (redaction, json) =
		redaction_with(services, room, alice, Redacts { target: &target, content }, &state_lock)
			.await?;

	append(services, &redaction, json, &state_lock).await?;

	assert_eq!(
		thread_position(services, &root).await?,
		(Some(1), Some(redaction.event_id.to_string())),
		"the redaction counted and latest, the reply off"
	);

	Ok(())
}

/// A redaction decides its refund from the receipt stamp its counter's lock
/// guards, not one read before it waited for that lock.
///
/// Held on the member's counter, the redaction parks before its count; a stamp
/// at the target, written meanwhile, keeps the member's count.
#[tokio::test]
async fn a_redaction_refunds_by_the_stamp_its_lock_guards() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, alice, bob) = (room_id!("!stamp:localhost"), alice(), bob());

	joined(services, room).await?;

	let state_lock = services.state.mutex.lock(room).await;
	let mention = json!({
		"msgtype": "m.text",
		"body": "counted",
		"m.mentions": { "user_ids": [bob] },
	});

	let target = send(services, room, alice, mention, &state_lock).await?;
	let target_id = pdu_id(services, &target).await?;
	let counter = serialize_to_vec((bob, room))?;
	let (redaction, json) = redaction_of(services, room, alice, &target, &state_lock).await?;
	let guard = services
		.pusher
		.lock_counters(once((room.to_owned(), bob.to_owned())))
		.await;

	// Pinned, so the append the probe leaves parked is the one awaited later.
	let mut append = pin!(append(services, &redaction, json, &state_lock));

	assert!(pending_after(PARKED, append.as_mut()).await, "it waits for the counter");
	assert!(
		pdu_id(services, &redaction.event_id)
			.await
			.is_err(),
		"holding no row"
	);

	services.db["roomuserid_lastnotificationread"]
		.put((room, bob), target_id.pdu_count().into_unsigned());

	drop(guard);
	append.await?;

	assert_eq!(count(services, &counter), 1, "the count kept, the target read");

	Ok(())
}

/// Creates a v11 room `alice` created and `bob` joined, both local accounts.
pub(super) async fn joined(services: &Services, room: &RoomId) -> Result {
	for user in [alice(), bob()] {
		services
			.users
			.create(user, Some("password"), None)
			.await?;
	}

	invite(services, room, alice(), bob()).await?;

	let state_lock = services.state.mutex.lock(room).await;
	let join = RoomMemberEventContent::new(MembershipState::Join);

	services
		.timeline
		.build_and_append_pdu(PduBuilder::state(bob().as_str(), &join), bob(), room, &state_lock)
		.await
		.map(drop)
}

async fn redaction_of(
	services: &Services,
	room: &RoomId,
	sender: &UserId,
	target: &EventId,
	state_lock: &RoomMutexGuard,
) -> Result<(PduEvent, CanonicalJsonObject)> {
	let content = json!({ "redacts": target });

	redaction_with(services, room, sender, Redacts { target, content }, state_lock).await
}

/// Builds a redaction of its target with the content given.
///
/// The content's `redacts` must name the same event as `target`; the builder
/// copies the two independently.
async fn redaction_with(
	services: &Services,
	room: &RoomId,
	sender: &UserId,
	Redacts { target, content }: Redacts<'_>,
	state_lock: &RoomMutexGuard,
) -> Result<(PduEvent, CanonicalJsonObject)> {
	let builder = PduBuilder {
		event_type: TimelineEventType::RoomRedaction,
		content: Raw::new(&from_value(content)?)?,
		redacts: Some(target.to_owned()),
		..PduBuilder::default()
	};

	services
		.timeline
		.build_pdu(builder, sender, room, state_lock)
		.await
}

fn redaction<'a>(room: &'a RoomId, sender: &'a UserId, target: &'a EventId) -> Redaction<'a> {
	Redaction {
		room,
		sender,
		target,
		content: json!({ "redacts": target }),
	}
}

async fn pdu_id(services: &Services, event_id: &EventId) -> Result<RawPduId> {
	services.timeline.get_pdu_id(event_id).await
}

/// Encodes the `tokenids` key of `word` in the event at `id`.
///
/// The layout is the search index's: the short room ID, the word, a separator
/// and the PDU ID.
fn token(id: RawPduId, word: &str) -> Vec<u8> {
	id.shortroomid()
		.into_iter()
		.chain(word.bytes())
		.chain([SEP])
		.chain(id.as_bytes().iter().copied())
		.collect()
}

/// Reports whether an expiry row for `event_id` exists, keyed by a second from
/// `since` through a minute after it.
///
/// Retention keys the row by the redaction's time, which the test brackets.
fn expires(services: &Services, event_id: &EventId, since: u64) -> bool {
	let mut seconds = since..=since.saturating_add(60);

	seconds.any(|secs| {
		serialize_to_vec((secs, event_id))
			.is_ok_and(|key| readable(services, "timeredacted_eventid", &key))
	})
}

fn stored(services: &Services, pdu_id: RawPduId) -> Result<Value> {
	let row = services.db["pduid_pdu"].get_blocking(&pdu_id)?;

	Ok(from_slice(&row)?)
}

/// Reports whether the event's row records its redaction.
///
/// An unreadable row reads as unredacted.
fn redacted(services: &Services, pdu_id: RawPduId) -> bool {
	stored(services, pdu_id).is_ok_and(|pdu| pdu["unsigned"]["redacted_because"].is_object())
}

async fn settled(
	services: &Services,
	target: &EventId,
	thread: &[u8],
	root: &EventId,
) -> Result<Settled> {
	let body = original_body(services, target).await?;
	let position = thread_position(services, root).await?;

	Ok((body, count(services, thread), position))
}

async fn original_body(services: &Services, event_id: &EventId) -> Result<Option<String>> {
	let original = services
		.retention
		.get_original_pdu_json(event_id)
		.await?;

	let body = to_value(original)?["content"]["body"]
		.as_str()
		.map(ToOwned::to_owned);

	Ok(body)
}

/// Returns a notification counter's value.
///
/// An absent counter reads as zero.
fn count(services: &Services, key: &[u8]) -> u64 {
	counter(services, "userroomid_notificationcount", key)
}

/// Returns a highlight counter's value.
///
/// An absent counter reads as zero.
fn highlights(services: &Services, key: &[u8]) -> u64 {
	counter(services, "userroomid_highlightcount", key)
}

fn counter(services: &Services, map: &str, key: &[u8]) -> u64 {
	services.db[map]
		.get_blocking(key)
		.deserialized()
		.unwrap_or(0)
}

/// Returns the root's thread count and latest reply, as stored.
///
/// Either is `None` when the stored summary lacks it.
async fn thread_position(
	services: &Services,
	root: &EventId,
) -> Result<(Option<u64>, Option<String>)> {
	let summary = thread_summary(services, root).await?;
	let latest = summary["latest_event"]["event_id"]
		.as_str()
		.map(ToOwned::to_owned);

	Ok((summary["count"].as_u64(), latest))
}

/// Reports whether the root at `root_id` names `reply` as its latest.
///
/// It reads the stored row; an unreadable row does not name it.
fn names_latest(services: &Services, root_id: RawPduId, reply: &EventId) -> bool {
	stored(services, root_id).is_ok_and(|root| {
		root["unsigned"]["m.relations"]["m.thread"]["latest_event"]["event_id"] == reply.as_str()
	})
}

/// Gives a stored reply a thread summary counting itself.
///
/// Normal thread recording cannot produce this summary.
fn store_summary(services: &Services, pdu_id: RawPduId, latest: &EventId) -> Result {
	let mut pdu = stored(services, pdu_id)?;

	pdu["unsigned"]["m.relations"] = json!({
		"m.thread": { "count": 1, "latest_event": { "event_id": latest } },
	});

	services.db["pduid_pdu"].insert(pdu_id.as_bytes(), to_vec(&pdu)?);

	Ok(())
}
