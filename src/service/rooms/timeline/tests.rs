//! Checks timeline reads and key-boundary behavior.
//!
//! Missing and unreadable rows remain distinct across accepted and outlier
//! storage. Forward scans preserve the lowest valid backfilled count.

use std::{
	collections::BTreeSet,
	iter::empty,
	pin::pin,
	sync::{
		Arc, OnceLock,
		atomic::{AtomicBool, AtomicU64, Ordering},
	},
	task::{Wake, Waker},
};

use futures::{StreamExt, TryStreamExt};
use http::StatusCode;
use ruma::{
	CanonicalJsonObject, EventId, OwnedEventId, RoomId, TransactionId, UserId,
	api::{
		appservice::{Namespaces, Registration},
		error::ErrorKind,
	},
	device_id, event_id,
	events::{
		StateEventType,
		room::{
			member::{MembershipState, RoomMemberEventContent},
			message::RoomMessageEventContent,
		},
	},
	room_id, user_id,
};
use serde_json::{Value, from_value, json, to_value};
use tuwunel_core::{Error, Result, config::Figment, utils::result::NotFound};
use tuwunel_database::{SEP, Txn};
use tuwunel_matrix::pdu::{PduBuilder, PduEvent};

use super::{
	Direction, PduCount, PduId, RawPduId, Rewrite, RoomMutexGuard, Service,
	append::{Placement, copies_push_rule},
	purge::Purge,
};
use crate::{
	Service as _, Services,
	rooms::obligations::{
		Audience,
		key::{audience, encode, tag},
	},
	test_utils::{
		Redaction, appservice_registration, fixture, invite, loaded_fixture, pdu_id, pdu_json,
		poll_once, redact, send,
	},
	transaction_ids::{ClientTxn, RoomScope, RoomTxn},
};

mod at_write;
mod frontier;
mod legacy;
mod local_state;
mod member;
mod nesting;
mod redaction;
mod related;
mod reservation;

/// The body each batch test stages.
const MESSAGE_BODY: &str = "Batched words";

/// A staged key, with its map's name.
type StagedKey = (String, Vec<u8>);

/// A key a watcher reads, with its map's name.
type WatchedKey = (&'static str, Vec<u8>);

struct RetiredAtStateWrite {
	services: Arc<Services>,
	retired: AtomicU64,
	row_stored: Arc<AtomicBool>,
	row_before_state: AtomicBool,
}

struct TimelineStored(Arc<AtomicBool>);

/// Records, as its watcher first notifies, whether each of its keys is
/// readable.
///
/// Only the first wake counts: a later one could follow a separate write and
/// hide an early notification.
struct ReadableAtWrite {
	services: Arc<Services>,
	keys: Vec<WatchedKey>,
	readable: OnceLock<bool>,
}

#[tokio::test]
async fn get_preserves_unreadable_rows() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let timeline = &services.timeline;
	let event = event_id!("$lookup:localhost");
	let id = pdu_id(1);
	let valid: &[u8] = b"{}";
	let corrupt: &[u8] = b"{";
	let cases = [
		(Some(corrupt), None, "corrupt"),
		(None, Some(corrupt), "corrupt"),
		(Some(corrupt), Some(corrupt), "corrupt"),
		(None, None, "missing"),
		(Some(valid), None, "found"),
		(None, Some(valid), "found"),
		(Some(valid), Some(corrupt), "found"),
		(Some(corrupt), Some(valid), "found"),
		(Some(valid), Some(valid), "found"),
	];

	for (accepted, outlier, expected) in cases {
		services.db["eventid_pduid"].remove(event);
		services.db["pduid_pdu"].remove(&id);
		services.db["eventid_outlierpdu"].remove(event);
		if let Some(bytes) = accepted {
			services.db["eventid_pduid"].insert(event, id.as_bytes());
			services.db["pduid_pdu"].insert(&id, bytes);
		}

		if let Some(bytes) = outlier {
			services.db["eventid_outlierpdu"].insert(event, bytes);
		}

		// Warm both lookups so the accepted failure precedes the missing outlier.
		timeline
			.get_non_outlier_pdu_json(event)
			.await
			.ok();

		timeline.get_outlier_pdu_json(event).await.ok();

		let result = timeline.get_pdu_json(event).await.present();
		let outcome = match result {
			| Ok(Some(_)) => "found",
			| Ok(None) => "missing",
			| Err(Error::Json(_)) => "corrupt",
			| Err(error) => return Err(error),
		};

		assert_eq!(outcome, expected, "accepted={accepted:?}, outlier={outlier:?}");
	}

	Ok(())
}

#[test]
fn forward_backfilled_zero_stays_at_lower_bound() {
	let pdu_id = Service::pdu_count_to_id(1, PduCount::Backfilled(0), Direction::Forward);

	assert_eq!(pdu_id.pdu_count(), PduCount::Backfilled(0));
}

#[tokio::test]
async fn accepting_an_invite_installs_state_before_publishing_the_join() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!publication:localhost");
	let creator = user_id!("@creator:localhost");
	let member = user_id!("@member:localhost");

	invite(services, room, creator, member).await?;
	let state_lock = services.state.mutex.lock(room).await;
	let shortroomid = services.short.get_shortroomid(room).await?;
	let row_stored = Arc::new(AtomicBool::new(false));
	let row_waker = Waker::from(Arc::new(TimelineStored(row_stored.clone())));
	let row_watcher =
		pin!(services.db["pduid_pdu"].watch_raw_prefix_once(shortroomid.to_be_bytes()));

	assert!(poll_once(row_watcher, &row_waker).is_pending());

	let observed = Arc::new(RetiredAtStateWrite {
		services: services.clone(),
		// A missing notification must fail the publication assertion too.
		retired: AtomicU64::new(u64::MAX),
		row_stored,
		row_before_state: AtomicBool::new(false),
	});

	let waker = Waker::from(observed.clone());
	let watcher = pin!(services.db["roomid_shortstatehash"].watch_raw_prefix_once(room));
	assert!(poll_once(watcher, &waker).is_pending());

	let builder =
		PduBuilder::state(member.as_str(), &RoomMemberEventContent::new(MembershipState::Join));

	let join = services
		.timeline
		.build_and_append_pdu(builder, member, room, &state_lock)
		.await?;

	let PduCount::Normal(count) = services.timeline.get_pdu_count(&join).await? else {
		panic!("join must have an accepted timeline position");
	};

	assert!(
		observed.row_before_state.load(Ordering::SeqCst),
		"current state referenced a join before its timeline row existed"
	);
	assert!(
		observed.retired.load(Ordering::SeqCst) < count,
		"join was published before its current state was installed"
	);

	let current = services
		.state_accessor
		.room_state_get_id(room, &StateEventType::RoomMember, member.as_str())
		.await?;

	assert_eq!(current, join);
	assert!(services.globals.current_count() >= count);
	Ok(())
}

#[tokio::test]
async fn redacting_an_edit_records_the_thread_replies_it_has() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!adopt:localhost");
	let creator = user_id!("@creator:localhost");

	invite(services, room, creator, user_id!("@member:localhost")).await?;

	let state_lock = services.state.mutex.lock(room).await;

	// Redacting the edit lets it root a thread, and the reply it has counts.
	let edit = edit_with_reply(services, room, creator, &state_lock).await?;
	let content = json!({ "redacts": edit });
	let redaction = Redaction {
		room,
		sender: creator,
		target: &edit,
		content,
	};

	redact(services, redaction, &state_lock).await?;
	assert_eq!(thread_summary(services, &edit).await?["count"], json!(1));

	// A redaction that also replies in the thread counts once, as its latest.
	let edit = edit_with_reply(services, room, creator, &state_lock).await?;
	let thread = json!({ "rel_type": "m.thread", "event_id": edit });
	let content = json!({ "redacts": edit, "m.relates_to": thread });
	let redaction = Redaction {
		room,
		sender: creator,
		target: &edit,
		content,
	};

	let redaction = redact(services, redaction, &state_lock).await?;
	let summary = thread_summary(services, &edit).await?;

	assert_eq!(
		(&summary["count"], &summary["latest_event"]["event_id"]),
		(&json!(2), &json!(redaction))
	);

	Ok(())
}

/// An event for a room this server holds no state for is forbidden, not a
/// server error.
///
/// The room has no frontier to build on because it does not exist here, the
/// case of a client sending to a room this server was never in.
#[tokio::test]
async fn an_event_in_an_unknown_room_is_forbidden() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!unknown:localhost");
	let state_lock = services.state.mutex.lock(room).await;
	let error = refused(services, room, user_id!("@sender:localhost"), &state_lock).await;

	assert_eq!(
		(error.status_code(), error.kind()),
		(StatusCode::FORBIDDEN, ErrorKind::Forbidden),
		"{error}"
	);

	Ok(())
}

/// An event for a held room whose frontier is gone reports the room's state as
/// inconsistent.
///
/// Its state snapshot shows that the room is held here, so the empty frontier
/// is damage rather than an unknown room. After the snapshot mapping is
/// removed, the surviving timeline must still produce that error, and so it
/// must once the short room ID mapping is gone too, as an interrupted purge
/// can leave it.
#[tokio::test]
async fn an_event_in_a_held_room_with_no_frontier_is_inconsistent() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!frontierless:localhost");
	let creator = user_id!("@creator:localhost");
	let state_lock = frontierless(services, room, creator).await?;
	let error = refused(services, room, creator, &state_lock).await;

	assert!(empty_frontier(&error), "{error}");

	services
		.state
		.delete_room_shortstatehash(room, &state_lock)?;

	let error = refused(services, room, creator, &state_lock).await;

	assert!(empty_frontier(&error), "{error}");

	services.short.delete_shortroomid(room).await?;

	let error = refused(services, room, creator, &state_lock).await;

	assert!(empty_frontier(&error), "{error}");

	Ok(())
}

fn empty_frontier(error: &Error) -> bool {
	matches!(
		error,
		Error::InconsistentRoomState(message, _) if message.contains("no forward extremities")
	)
}

/// An event for a room holding only its state snapshot reports the room's
/// state as inconsistent, and is forbidden once the snapshot is gone too.
///
/// The snapshot alone shows that the room is held here, and a snapshot mapping
/// that cannot be read returns the read's error. With its timeline and its
/// snapshot mapping both removed, as a purge leaves it, the room is unknown.
#[tokio::test]
async fn an_event_in_a_room_holding_only_its_state_is_inconsistent() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!timelineless:localhost");
	let creator = user_id!("@creator:localhost");
	let state_lock = frontierless(services, room, creator).await?;

	services.timeline.delete_pdus(room).await?;

	let error = refused(services, room, creator, &state_lock).await;

	assert!(empty_frontier(&error), "{error}");

	services.db["roomid_shortstatehash"].insert(room, b"bad");

	let unreadable = services
		.state
		.get_room_shortstatehash(room)
		.await
		.expect_err("the snapshot mapping must be unreadable");

	let error = refused(services, room, creator, &state_lock).await;

	assert_eq!(error.to_string(), unreadable.to_string());

	services
		.state
		.delete_room_shortstatehash(room, &state_lock)?;

	let error = refused(services, room, creator, &state_lock).await;

	assert_eq!(
		(error.status_code(), error.kind()),
		(StatusCode::FORBIDDEN, ErrorKind::Forbidden),
		"{error}"
	);

	Ok(())
}

/// An event for a room whose only trace is an accepted event missing from the
/// timestamp index reports the room's state as inconsistent.
///
/// An older release wrote events without that index, so the room's rows under
/// its short ID still show that it is held here.
#[tokio::test]
async fn an_event_in_a_room_held_only_by_unindexed_events_is_inconsistent() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!unindexed:localhost");
	let shortroomid = services
		.short
		.get_or_create_shortroomid(room)
		.await?;

	let row: RawPduId = PduId { shortroomid, count: PduCount::Normal(1) }.into();

	services.db["pduid_pdu"].insert(&row, b"{}");

	let state_lock = services.state.mutex.lock(room).await;
	let error = refused(services, room, user_id!("@sender:localhost"), &state_lock).await;

	assert!(empty_frontier(&error), "{error}");

	Ok(())
}

/// A room whose only trace is a frontier row that cannot be decoded is held.
///
/// The classifier reads the frontier's raw keys, so the row is damage rather
/// than an unknown room. A local event's parent scan returns the row's read
/// error before any refusal, so the classifier is called directly.
#[tokio::test]
async fn a_room_whose_only_trace_is_an_unreadable_frontier_row_is_held() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!unreadable:localhost");
	let leaf = [room.as_bytes(), &[SEP], b"\xC3\x28"].concat();

	services.db["roomid_pduleaves"].insert(&leaf, b"");

	assert!(services.timeline.holds_room(room).await?);

	Ok(())
}

/// A local event in a room whose frontier holds an undecodable row is refused
/// with the row's read error, storing nothing, and a signed message's band
/// over that frontier fails with the same error.
///
/// The event replaces the whole frontier, so a parent scan skipping the row
/// would drop that leaf unreferenced, while the replacement's own scan reads
/// raw keys and would succeed.
#[tokio::test]
async fn a_local_event_over_an_unreadable_frontier_row_is_refused() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!damaged:localhost");
	let creator = user_id!("@creator:localhost");

	invite(services, room, creator, user_id!("@member:localhost")).await?;

	let leaves = &services.db["roomid_pduleaves"];
	let prefix = [room.as_bytes(), &[SEP]].concat();
	let undecodable = [prefix.as_slice(), b"\xC3\x28"].concat();
	let latest = services.timeline.latest_pdu_in_room(room).await?;
	let shortstatehash = services
		.state
		.get_room_shortstatehash(room)
		.await?;

	leaves.insert(&undecodable, b"");

	let scanned: Result<Vec<OwnedEventId>> = services
		.state
		.forward_extremities_checked(room)
		.map_ok(ToOwned::to_owned)
		.try_collect()
		.await;

	let unreadable = scanned.expect_err("the frontier scan must fail");
	let state_lock = services.state.mutex.lock(room).await;
	let content = json!({"msgtype": "m.text", "body": MESSAGE_BODY});
	let error = send(services, room, creator, content, &state_lock)
		.await
		.expect_err("the event must be refused");

	let band_error = services
		.event_handler
		.compute_remaining_extremities(room, &latest)
		.await
		.expect_err("the band must fail");

	let rows: Vec<Vec<u8>> = leaves
		.raw_keys_prefix(&prefix)
		.map_ok(ToOwned::to_owned)
		.try_collect()
		.await?;

	let readable = [prefix.as_slice(), latest.event_id.as_bytes()].concat();
	let after = services.timeline.latest_pdu_in_room(room).await?;
	let state_after = services
		.state
		.get_room_shortstatehash(room)
		.await?;

	assert_eq!(error.to_string(), unreadable.to_string(), "the row's read error");
	assert_eq!(band_error.to_string(), unreadable.to_string(), "and the band's");
	assert_eq!(rows, [readable, undecodable], "both leaves stay");
	assert_eq!(after.event_id, latest.event_id, "no event is stored");
	assert_eq!(state_after, shortstatehash, "and the room's state is unchanged");

	Ok(())
}

/// An event for a room whose short room ID mapping cannot be read returns the
/// read's error.
///
/// The room has no other trace, so taking the failed read for an absence would
/// answer that the room does not exist.
#[tokio::test]
async fn an_event_in_a_room_with_an_unreadable_short_id_returns_the_read_error() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!unmapped:localhost");

	services.db["roomid_shortroomid"].insert(room, b"bad");

	let unreadable = services
		.short
		.get_shortroomid(room)
		.await
		.expect_err("the short room ID must be unreadable");

	let state_lock = services.state.mutex.lock(room).await;
	let error = refused(services, room, user_id!("@sender:localhost"), &state_lock).await;

	assert_eq!(error.to_string(), unreadable.to_string());

	Ok(())
}

/// An appended event's references and frontier commit in its row's write.
///
/// A batch notifies its watchers only after its write. The event's id mapping,
/// readable when either map first notifies, shows neither was written ahead of
/// the event's row; its leaf and its parent's reference, readable when the
/// mapping first notifies, show neither was written after it.
/// The band keeps a sibling leaf, which the replacement deletes with the old
/// band and puts back.
#[tokio::test]
async fn an_append_commits_its_references_and_frontier_with_its_row() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!frontier:localhost");
	let creator = user_id!("@creator:localhost");
	let sibling = event_id!("$sibling:localhost");

	invite(services, room, creator, user_id!("@member:localhost")).await?;

	let state_lock = services.state.mutex.lock(room).await;
	let builder = PduBuilder::timeline(&RoomMessageEventContent::text_plain(MESSAGE_BODY));
	let (pdu, json) = services
		.timeline
		.build_pdu(builder, creator, room, &state_lock)
		.await?;

	let sibling_leaf = [room.as_bytes(), &[SEP], sibling.as_bytes()].concat();

	services.db["roomid_pduleaves"].insert(&sibling_leaf, sibling.as_bytes());

	let parent = pdu
		.prev_events
		.first()
		.expect("the event has a parent");

	let leaf = [room.as_bytes(), &[SEP], pdu.event_id.as_bytes()].concat();
	let reference = [room.as_bytes(), &[SEP], parent.as_bytes()].concat();
	let mapping = || vec![("eventid_pduid", pdu.event_id.as_bytes().to_vec())];
	let watch = |keys| {
		Arc::new(ReadableAtWrite {
			services: services.clone(),
			keys,
			readable: OnceLock::new(),
		})
	};

	let (frontier, references) = (watch(mapping()), watch(mapping()));
	let row = watch(vec![("roomid_pduleaves", leaf), ("referencedevents", reference)]);
	let frontier_watcher = pin!(services.db["roomid_pduleaves"].watch_raw_prefix_once(room));
	let references_watcher = pin!(services.db["referencedevents"].watch_raw_prefix_once(room));
	let row_watcher = pin!(services.db["eventid_pduid"].watch_raw_prefix_once(&pdu.event_id));

	assert!(poll_once(frontier_watcher, &Waker::from(frontier.clone())).is_pending());
	assert!(poll_once(references_watcher, &Waker::from(references.clone())).is_pending());
	assert!(poll_once(row_watcher, &Waker::from(row.clone())).is_pending());

	let band: [&EventId; 2] = [sibling, &pdu.event_id];

	services
		.timeline
		.append_pdu(&pdu, json, band.into_iter(), None, &state_lock)
		.await?;

	let leaves: BTreeSet<_> = services
		.state
		.get_forward_extremities(room)
		.map(ToOwned::to_owned)
		.collect()
		.await;

	let referenced = services
		.pdu_metadata
		.is_event_referenced(room, parent)
		.await?;

	assert_eq!(frontier.readable.get(), Some(&true), "the frontier rode the event's write");
	assert_eq!(references.readable.get(), Some(&true), "and so did its references");
	assert_eq!(row.readable.get(), Some(&true), "neither of them after the row");
	assert_eq!(leaves, BTreeSet::from(band.map(ToOwned::to_owned)), "the frontier is the band");
	assert!(referenced, "its parent is referenced");

	Ok(())
}

#[tokio::test]
async fn an_append_stages_its_search_record_in_the_events_write() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let id = pdu_id(7);
	let (pdu, json) = batched(event_id!("$message:localhost"))?;
	let keys = placed(services, (&pdu, &json), id, None);

	assert!(keys.contains(&key("pduid_pdu", id.as_bytes())), "the event's row");
	assert!(
		keys.contains(&key("roomeffectpdu_obligation", &encode(&id, tag::SEARCH))),
		"and its search record"
	);

	Ok(())
}

#[tokio::test]
async fn a_local_append_stages_its_federation_record_in_the_events_write() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (local, ingress) = (pdu_id(10), pdu_id(11));
	let (pdu, json) = batched(event_id!("$handed:localhost"))?;
	let local_keys = placed(services, (&pdu, &json), local, Some(Audience::RoomAndTarget));
	let ingress_keys = placed(services, (&pdu, &json), ingress, None);
	let record = encode(&local, tag::FEDERATION);
	let value = services.db["roomeffectpdu_obligation"]
		.get(&record)
		.await?;

	assert!(local_keys.contains(&key("pduid_pdu", local.as_bytes())), "the event's row");
	assert!(
		local_keys.contains(&key("roomeffectpdu_obligation", &record)),
		"and its federation record"
	);

	assert_eq!(audience(&value), Audience::RoomAndTarget, "naming the audience");
	assert!(
		!ingress_keys
			.contains(&key("roomeffectpdu_obligation", &encode(&ingress, tag::FEDERATION))),
		"an event a peer sent stages none"
	);

	Ok(())
}

#[tokio::test]
async fn a_relayed_copy_commits_its_answer_and_record_in_one_late_write() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let id = pdu_id(12);
	let (pdu, json) = batched(event_id!("$relayed:localhost"))?;
	let room_txn = RoomTxn {
		user_id: &pdu.sender,
		device_id: Some(device_id!("DEVICE")),
		txn_id: "relayed".into(),
		room_id: &pdu.room_id,
	};

	let scope = RoomScope::Send("m.room.message");

	placed(services, (&pdu, &json), id, None);

	let answered =
		services
			.timeline
			.already_placed(&pdu, &id, Some(ClientTxn::Room(room_txn, scope)))?;

	let record = services.db["roomeffectpdu_obligation"]
		.get(&encode(&id, tag::FEDERATION))
		.await?;

	let response = services
		.transaction_ids
		.existing_room_txnid(room_txn, scope)
		.await?;

	assert_eq!(answered, pdu.event_id, "the copy answers the send");
	assert_eq!(audience(&record), Audience::RoomAndTarget, "its record names the audience");
	assert_eq!(&*response, pdu.event_id.as_bytes(), "the transaction records the copy");
	assert_eq!(services.obligations.unwritten_hints(), 0, "hinted once both committed");

	Ok(())
}

#[tokio::test]
async fn an_append_stages_its_appservice_record_before_the_registry_loads() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (pdu, json) = batched(event_id!("$early:localhost"))?;
	let local = stages_appservice(services, (&pdu, &json), pdu_id(13), Some(Audience::Room));
	let ingress = stages_appservice(services, (&pdu, &json), pdu_id(14), None);

	assert!(local, "a local event's write stages its appservice record");
	assert!(ingress, "as does the write of an event a peer sent");

	Ok(())
}

#[tokio::test]
async fn a_loaded_registry_stages_appservice_records_while_a_registration_has_a_url() -> Result {
	let Some(fixture) = loaded_fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let appservice = &services.appservice;
	let (pdu, json) = batched(event_id!("$loaded:localhost"))?;
	let empty = stages_appservice(services, (&pdu, &json), pdu_id(15), None);

	appservice
		.register_appservice(urlless("silent"))
		.await?;

	let silent = stages_appservice(services, (&pdu, &json), pdu_id(16), None);

	appservice
		.register_appservice(appservice_registration("bridge", Namespaces::new()))
		.await?;

	let receiving = stages_appservice(services, (&pdu, &json), pdu_id(17), None);

	appservice.unregister_appservice("bridge").await?;

	let unregistered = stages_appservice(services, (&pdu, &json), pdu_id(18), None);

	appservice
		.register_appservice(appservice_registration("bridge", Namespaces::new()))
		.await?;

	appservice
		.register_appservice(urlless("bridge"))
		.await?;

	let replaced = stages_appservice(services, (&pdu, &json), pdu_id(20), None);

	assert!(!empty, "an empty registry stages none");
	assert!(!silent, "nor one whose only registration has no URL");
	assert!(receiving, "a registration with a URL stages one");
	assert!(!unregistered, "until it is unregistered");
	assert!(!replaced, "or replaced by one without a URL");

	Ok(())
}

#[tokio::test]
async fn a_registration_loaded_at_boot_stages_appservice_records() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let appservice = &services.appservice;
	let (pdu, json) = batched(event_id!("$booted:localhost"))?;

	appservice
		.load_appservice(appservice_registration("bridge", Namespaces::new()))
		.await?;

	appservice
		.load_appservice(urlless("silent"))
		.await?;

	appservice.clone().worker().await?;

	let staged = stages_appservice(services, (&pdu, &json), pdu_id(19), None);

	assert!(staged, "a registration with a URL loaded before a URL-less one stages one");

	Ok(())
}

#[tokio::test]
async fn an_append_stages_its_client_transaction_in_the_events_write() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (pdu, json) = batched(event_id!("$answered:localhost"))?;
	let room_txn = RoomTxn {
		user_id: &pdu.sender,
		device_id: Some(device_id!("DEVICE")),
		txn_id: "scoped".into(),
		room_id: &pdu.room_id,
	};

	let scope = RoomScope::Send("m.room.message");
	let legacy_id: &TransactionId = "legacy".into();
	let legacy = ClientTxn::Legacy {
		user_id: &pdu.sender,
		device_id: None,
		txn_id: legacy_id,
	};

	answered(services, (&pdu, &json), pdu_id(8), ClientTxn::Room(room_txn, scope));
	answered(services, (&pdu, &json), pdu_id(9), legacy);

	let scoped = services
		.transaction_ids
		.existing_room_txnid(room_txn, scope)
		.await?;

	let unscoped = services
		.transaction_ids
		.existing_txnid(&pdu.sender, None, legacy_id)
		.await?;

	assert_eq!(&*scoped, pdu.event_id.as_bytes(), "the scoped key answers the event");
	assert_eq!(&*unscoped, pdu.event_id.as_bytes(), "as does the unscoped one");

	Ok(())
}

#[tokio::test]
async fn a_redaction_stages_its_targets_deindex_in_the_rewrite() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let id = pdu_id(8);
	let (_, json) = batched(event_id!("$redacted:localhost"))?;
	let rewrite = Rewrite {
		indexed: Some(MESSAGE_BODY),
		..Rewrite::default()
	};

	let txn = services
		.timeline
		.redaction_txn(&id, &json, rewrite);

	assert_words_beside_row(&staged(&txn), &id);

	Ok(())
}

#[tokio::test]
async fn a_rewrite_stages_its_adoption_record_beside_the_row() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let id = pdu_id(8);
	let (_, json) = batched(event_id!("$rooted:localhost"))?;
	let staging = &mut services.obligations.staging(None);
	let rewrite = Rewrite {
		adoption: Some(staging),
		..Rewrite::default()
	};

	let txn = services
		.timeline
		.redaction_txn(&id, &json, rewrite);

	let keys = staged(&txn);

	assert!(keys.contains(&key("pduid_pdu", id.as_bytes())), "the rewritten row");
	assert!(
		keys.contains(&key("roomeffectpdu_obligation", &encode(&id, tag::ADOPT_REPLIES))),
		"and its adoption record share one write"
	);

	Ok(())
}

#[tokio::test]
async fn a_purge_stages_its_deindex_and_records_in_the_row_delete() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let id = pdu_id(9);
	let purge = Purge {
		room_id: room_id!("!batch:localhost"),
		pdu_id: &id,
		event_id: event_id!("$purged:localhost"),
		ts: 1,
		text: Some(MESSAGE_BODY),
	};

	let keys = staged(&services.timeline.purge_txn(purge));

	assert_words_beside_row(&keys, &id);
	assert!(
		keys.contains(&key("roomeffectpdu_obligation", &encode(&id, tag::SEARCH))),
		"with its search record's delete"
	);

	Ok(())
}

#[tokio::test]
async fn a_backfill_stages_its_words_in_the_prepend() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let id = pdu_id(10);
	let (pdu, json) = batched(event_id!("$backfilled:localhost"))?;
	let txn = services.timeline.backfill_txn(&id, &pdu, &json);

	assert_words_beside_row(&staged(&txn), &id);

	Ok(())
}

/// Only a join replacing none of the user's joins copies their push rule.
///
/// A join over an outlier join replaces a join whose position is unknown, so
/// it is a profile change and copies nothing.
#[test]
fn only_a_join_replacing_no_join_copies_the_push_rule() {
	let join = MembershipState::Join;
	let replaced = Some(PduCount::Normal(7));

	assert!(copies_push_rule(&join, None), "a fresh join copied no rule");
	assert!(!copies_push_rule(&join, Some(replaced)), "a profile change copied the rule");
	assert!(
		!copies_push_rule(&join, Some(None)),
		"a join over an outlier join copied the rule"
	);

	assert!(!copies_push_rule(&MembershipState::Leave, None), "a leave copied the rule");
}

/// Builds a room its creator has joined, then empties its frontier.
///
/// The returned guard holds the room's state lock.
async fn frontierless(
	services: &Services,
	room: &RoomId,
	creator: &UserId,
) -> Result<RoomMutexGuard> {
	invite(services, room, creator, user_id!("@member:localhost")).await?;

	let state_lock = services.state.mutex.lock(room).await;

	services
		.state
		.set_forward_extremities(room, empty(), &state_lock)
		.await?;

	Ok(state_lock)
}

async fn refused(
	services: &Services,
	room: &RoomId,
	sender: &UserId,
	state_lock: &RoomMutexGuard,
) -> Error {
	let text = json!({ "msgtype": "m.text", "body": "text" });

	send(services, room, sender, text, state_lock)
		.await
		.expect_err("the message must be refused")
}

/// Sends a message, an edit of it, and a thread reply to the edit.
///
/// The edit is a relation's child, so the reply is accepted but not counted.
async fn edit_with_reply(
	services: &Services,
	room: &RoomId,
	sender: &UserId,
	state_lock: &RoomMutexGuard,
) -> Result<OwnedEventId> {
	let text = json!({ "msgtype": "m.text", "body": "text" });
	let target = send(services, room, sender, text.clone(), state_lock).await?;
	let replace = json!({ "rel_type": "m.replace", "event_id": target });
	let edit = json!({ "body": "* text", "m.new_content": text, "m.relates_to": replace });
	let edit = send(services, room, sender, edit, state_lock).await?;
	let thread = json!({ "rel_type": "m.thread", "event_id": edit });
	let reply = json!({ "msgtype": "m.text", "body": "reply", "m.relates_to": thread });

	send(services, room, sender, reply, state_lock).await?;

	Ok(edit)
}

async fn thread_summary(services: &Services, event_id: &EventId) -> Result<Value> {
	let pdu_id = services.timeline.get_pdu_id(event_id).await?;
	let pdu = services
		.timeline
		.get_pdu_json_from_id(&pdu_id)
		.await?;

	let summary = to_value(pdu)?["unsigned"]["m.relations"]["m.thread"].clone();

	Ok(summary)
}

/// Builds a message holding [`MESSAGE_BODY`], as an event and its JSON.
fn batched(event_id: &EventId) -> Result<(PduEvent, CanonicalJsonObject)> {
	let content = json!({"msgtype": "m.text", "body": MESSAGE_BODY});
	let event = pdu_json(
		event_id,
		room_id!("!batch:localhost"),
		user_id!("@sender:localhost"),
		"m.room.message",
		&content,
	);

	Ok((from_value(event.clone())?, from_value(event)?))
}

/// Commits the write placing the event at `id` for `audience`, returning
/// each key it staged.
///
/// The keys are read before the commit, so a test sees which writes shared
/// the event's batch.
fn placed(
	services: &Services,
	(pdu, json): (&PduEvent, &CanonicalJsonObject),
	id: RawPduId,
	audience: Option<Audience>,
) -> Vec<StagedKey> {
	let placement = Placement {
		pdu_id: &id,
		pdu,
		json,
		client_txn: None,
		audience,
	};

	let staging = services.obligations.staging(None);
	let (txn, staging) = services
		.timeline
		.append_txn(services.db.txn(), placement, staging);

	let keys = staged(&txn);

	txn.execute();
	drop(staging);
	keys
}

fn urlless(id: &str) -> Registration {
	Registration {
		url: None,
		..appservice_registration(id, Namespaces::new())
	}
}

fn stages_appservice(
	services: &Services,
	event: (&PduEvent, &CanonicalJsonObject),
	id: RawPduId,
	audience: Option<Audience>,
) -> bool {
	placed(services, event, id, audience)
		.contains(&key("roomeffectpdu_obligation", &encode(&id, tag::APPSERVICE)))
}

/// Each key `txn` stages, with its map's name, in staging order.
fn staged(txn: &Txn) -> Vec<StagedKey> {
	txn.keys()
		.map(|(map, key)| (map.name().to_owned(), key.to_vec()))
		.collect()
}

/// Stages the event at `id` answering `client_txn` and asserts the answer
/// rides the event's row.
///
/// The batch then commits alone, so a lookup that finds the answer afterwards
/// shows the event's own write recorded it.
fn answered(
	services: &Services,
	(pdu, json): (&PduEvent, &CanonicalJsonObject),
	id: RawPduId,
	client_txn: ClientTxn<'_>,
) {
	let placement = Placement {
		pdu_id: &id,
		pdu,
		json,
		client_txn: Some(client_txn),
		audience: None,
	};

	let staging = services
		.obligations
		.staging(Some(services.globals.next_count()));

	let (txn, staging) = services
		.timeline
		.append_txn(services.db.txn(), placement, staging);

	let keys = staged(&txn);
	let answers = keys
		.iter()
		.filter(|(map, _)| map == "userdevicetxnid_response")
		.count();

	assert!(keys.contains(&key("pduid_pdu", id.as_bytes())), "the event's row");
	assert_eq!(answers, 1, "and one transaction answer in its batch");

	txn.execute();
	drop(staging);
}

/// Asserts that a batch stages the event's row with the rows of
/// [`MESSAGE_BODY`]'s words.
fn assert_words_beside_row(keys: &[StagedKey], id: &RawPduId) {
	assert!(keys.contains(&key("pduid_pdu", id.as_bytes())), "the event's row");

	for word in ["batched", "words"] {
		let token: Vec<_> = id
			.shortroomid()
			.into_iter()
			.chain(word.bytes())
			.chain([SEP])
			.chain(id.as_bytes().iter().copied())
			.collect();

		assert!(keys.contains(&key("tokenids", &token)), "in one batch with {word:?}");
	}
}

fn key(map: &str, key: &[u8]) -> StagedKey { (map.to_owned(), key.to_vec()) }

impl Wake for RetiredAtStateWrite {
	fn wake(self: Arc<Self>) { self.wake_by_ref(); }

	fn wake_by_ref(self: &Arc<Self>) {
		self.row_before_state
			.store(self.row_stored.load(Ordering::SeqCst), Ordering::SeqCst);

		self.retired
			.store(self.services.globals.current_count(), Ordering::SeqCst);
	}
}

impl Wake for TimelineStored {
	fn wake(self: Arc<Self>) { self.0.store(true, Ordering::SeqCst); }
}

impl Wake for ReadableAtWrite {
	fn wake(self: Arc<Self>) { self.wake_by_ref(); }

	fn wake_by_ref(self: &Arc<Self>) {
		let readable = self.keys.iter().all(|(map, key)| {
			self.services.db[*map]
				.exists_blocking(key)
				.is_ok()
		});

		self.readable.set(readable).ok();
	}
}
