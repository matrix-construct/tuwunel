mod private;

use std::{collections::BTreeMap, sync::OnceLock};

use futures::StreamExt;
use ruma::{
	MilliSecondsSinceUnixEpoch, RoomId, UserId,
	events::{
		AnySyncEphemeralRoomEvent,
		receipt::{ReceiptEvent, ReceiptThread, ReceiptType},
	},
	owned_event_id,
	serde::Raw,
	user_id,
};
use serde_json::{from_value, json};
use tuwunel_core::{Result, config::Figment};
use tuwunel_database::{Interfix, SEP, serialize_to_vec};
use tuwunel_matrix::pdu::PduCount;

use super::{
	Marked, PrivateRead,
	data::{position_advances, supersedes},
	pack_receipts_fallible, thread_kind_to_receipt,
};
use crate::test_utils::{fixture, released_after};

const ROOM: &str = "!room:example.com";
const USER: &str = "@user:example.com";
const THREAD_ROOT: &str = "$thread_root_event_id";
const COUNT: u64 = 42;

fn room() -> &'static RoomId { ROOM.try_into().unwrap() }
fn user() -> &'static UserId { USER.try_into().unwrap() }

#[test]
fn unthreaded_new_key_is_legacy_plus_separator() {
	let legacy = legacy_key();
	let new = new_key("");

	assert_eq!(&new[..legacy.len()], &*legacy);
	assert_eq!(new.len(), legacy.len() + 1);
	assert_eq!(*new.last().unwrap(), SEP);
}

fn legacy_key() -> Vec<u8> { row_key(COUNT, user(), None) }

fn new_key(kind: &str) -> Vec<u8> { row_key(COUNT, user(), Some(kind)) }

fn row_key(count: u64, user: &UserId, kind: Option<&str>) -> Vec<u8> {
	match kind {
		| Some(kind) => serialize_to_vec((room(), count, user, kind)),
		| None => serialize_to_vec((room(), count, user)),
	}
	.expect("serialize receipt key")
}

#[test]
fn main_key_appends_kind_after_separator() {
	let legacy = legacy_key();
	let main = new_key("main");

	assert_eq!(&main[..legacy.len()], &*legacy);
	assert_eq!(main[legacy.len()], SEP);
	assert_eq!(&main[legacy.len() + 1..], b"main");
}

#[test]
fn thread_key_appends_root_after_separator() {
	let legacy = legacy_key();
	let thread = new_key(THREAD_ROOT);

	assert_eq!(&thread[..legacy.len()], &*legacy);
	assert_eq!(thread[legacy.len()], SEP);
	assert_eq!(&thread[legacy.len() + 1..], THREAD_ROOT.as_bytes());
}

/// Sweep filter behavior under each (stored_kind, sweep_kind) pairing.
#[test]
fn sweep_filter_matrix() {
	let legacy = legacy_key();
	let empty = new_key("");
	let main = new_key("main");
	let thread_a = new_key(THREAD_ROOT);
	let thread_b = new_key("$other_root");

	assert!(replaces(&legacy, ""), "Unthreaded sweep catches legacy 3-tuple row");
	assert!(replaces(&empty, ""), "Unthreaded sweep catches own-shape row");
	assert!(!replaces(&main, ""), "Unthreaded sweep skips Main row");
	assert!(!replaces(&thread_a, ""), "Unthreaded sweep skips Thread row");

	assert!(!replaces(&legacy, "main"), "Main sweep does not touch legacy row");
	assert!(!replaces(&empty, "main"), "Main sweep does not touch Unthreaded row");
	assert!(replaces(&main, "main"), "Main sweep catches Main row");
	assert!(!replaces(&thread_a, "main"), "Main sweep does not touch Thread row");

	assert!(!replaces(&legacy, THREAD_ROOT), "Thread sweep does not touch legacy row");
	assert!(!replaces(&empty, THREAD_ROOT), "Thread sweep does not touch Unthreaded row");
	assert!(!replaces(&main, THREAD_ROOT), "Thread sweep does not touch Main row");
	assert!(replaces(&thread_a, THREAD_ROOT), "Thread sweep catches matching root");
	assert!(!replaces(&thread_b, THREAD_ROOT), "Thread sweep does not touch other root");
}

fn replaces(stored: &[u8], kind: &str) -> bool {
	let context = serialize_to_vec((user(), kind)).expect("serialize context");
	let room_prefix = serialize_to_vec((room(), Interfix)).expect("serialize room prefix");

	supersedes(&context, stored, &room_prefix)
}

/// A receipt replaces only rows of its own user, whatever another row ends in.
///
/// A thread kind from another server holds any text and a historical localpart
/// may hold an `@`, so both can end in this user's ID. A count's bytes can equal
/// the separator, so the user's own rows are read at the highest one.
#[test]
fn another_users_row_is_never_superseded() {
	let mallory = user_id!("@mallory:remote.example");
	let eve = user_id!("@eve@user:example.com");
	let others = [
		(mallory, Some(USER), ""),
		(mallory, Some("$x@user:example.com"), ""),
		(eve, None, ""),
		(eve, Some(""), ""),
		(eve, Some("main"), "main"),
	];

	for (user, stored, kind) in others {
		assert!(!replaces(&row_key(COUNT, user, stored), kind), "{user} {stored:?}");
	}

	for (stored, kind) in [(None, ""), (Some(""), ""), (Some("main"), "main")] {
		assert!(replaces(&row_key(u64::MAX, user(), stored), kind), "{stored:?}");
	}
}

/// Another user's receipt in a thread named after a user leaves that user's
/// receipts alone.
///
/// The first of the user's receipts names the same event, so it is refused if
/// the other row is taken for theirs. The second replaces the first and no
/// other row.
#[tokio::test]
async fn a_thread_named_after_a_user_leaves_their_receipt_alone() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let receipts = &fixture.services.read_receipt;
	let (alice, mallory) = (user(), user_id!("@mallory:remote.example"));
	let updates = [
		(mallory, "$latest", Some(USER)),
		(alice, "$latest", None),
		(alice, "$next", None),
	];

	for (user, event, thread) in updates {
		let receipt = receipt(user, event, thread)?;
		let stored = receipts
			.readreceipt_update(user, room(), &receipt)
			.await;

		assert!(stored, "{user} at {event}");
	}

	let rows: Vec<_> = receipts
		.readreceipts_since(room(), 0, None)
		.map(|(user, ..)| user.to_owned())
		.collect()
		.await;

	assert_eq!(rows, [mallory, alice]);

	Ok(())
}

fn receipt(user: &UserId, event: &str, thread: Option<&str>) -> Result<ReceiptEvent> {
	let receipt = match thread {
		| Some(thread) => json!({ "ts": 1, "thread_id": thread }),
		| None => json!({ "ts": 1 }),
	};

	let content = from_value(json!({ event: { "m.read": { user.as_str(): receipt } } }))?;

	Ok(ReceiptEvent { content, room_id: room().to_owned() })
}

/// Position comparison behind the public receipt gate.
///
/// A stored position of `None` means no row was found. A position of `None`
/// after resolution means the event is not in this server's timeline.
#[test]
fn position_advance_matrix() {
	let normal = |count| Some(PduCount::Normal(count));
	let backfilled = |count| Some(PduCount::Backfilled(count));

	assert!(position_advances(None, normal(1)), "absent stored position accepts");
	assert!(position_advances(None, None), "neither position resolved accepts");
	assert!(position_advances(normal(2), None), "unresolvable incoming accepts");
	assert!(position_advances(normal(1), normal(2)), "strictly greater advances");
	assert!(!position_advances(normal(2), normal(2)), "equal position rejects");
	assert!(!position_advances(normal(3), normal(2)), "lower position rejects");
	assert!(position_advances(backfilled(-1), normal(1)), "normal advances past backfilled");
	assert!(!position_advances(normal(1), backfilled(-1)), "backfilled sorts below normal");
}

#[test]
fn invalid_thread_kind_is_rejected() {
	thread_kind_to_receipt("not-an-event-id")
		.expect_err("invalid private receipt thread must fail");
}

/// MSC3771 per-thread `m.read.private` storage. `roomuserid_privateread`
/// stores the unthreaded marker as a 2-tuple `(room, user)` (legacy shape,
/// unchanged) and per-thread markers as 3-tuple `(room, user, kind)` rows.
/// The Interfix prefix excludes the legacy 2-tuple by construction so a
/// sweep of thread rows leaves the unthreaded marker intact.
mod private_read {
	use super::*;

	fn legacy_2tuple() -> Vec<u8> {
		serialize_to_vec((room(), user())).expect("serialize legacy 2-tuple key")
	}

	fn thread_3tuple(kind: &str) -> Vec<u8> {
		serialize_to_vec((room(), user(), kind)).expect("serialize 3-tuple key")
	}

	fn thread_prefix() -> Vec<u8> {
		serialize_to_vec((room(), user(), Interfix)).expect("serialize thread prefix")
	}

	#[test]
	fn legacy_2tuple_and_3tuple_are_byte_distinct() {
		let legacy = legacy_2tuple();
		let unthreaded = thread_3tuple("");
		let main = thread_3tuple("main");
		let thread = thread_3tuple(THREAD_ROOT);

		assert_ne!(legacy, unthreaded);
		assert_ne!(legacy, main);
		assert_ne!(legacy, thread);
		assert_eq!(&main[..legacy.len()], &*legacy);
		assert_eq!(main[legacy.len()], SEP);
	}

	#[test]
	fn interfix_prefix_excludes_legacy_2tuple_row() {
		let prefix = thread_prefix();
		let legacy = legacy_2tuple();

		assert!(
			!legacy.starts_with(&prefix),
			"legacy 2-tuple has no trailing SEP; cannot match thread prefix"
		);
		assert_eq!(prefix.len(), legacy.len() + 1);
		assert_eq!(&prefix[..legacy.len()], &*legacy);
		assert_eq!(*prefix.last().unwrap(), SEP);
	}

	#[test]
	fn interfix_prefix_includes_thread_rows() {
		let prefix = thread_prefix();

		assert!(thread_3tuple("").starts_with(&prefix));
		assert!(thread_3tuple("main").starts_with(&prefix));
		assert!(thread_3tuple(THREAD_ROOT).starts_with(&prefix));
	}

	#[test]
	fn distinct_thread_kinds_have_distinct_keys() {
		assert_ne!(thread_3tuple("main"), thread_3tuple(THREAD_ROOT));
		assert_ne!(thread_3tuple(THREAD_ROOT), thread_3tuple("$other_root"));
	}

	#[test]
	fn thread_sweep_preserves_legacy_unthreaded_row() {
		let prefix = thread_prefix();
		let legacy = legacy_2tuple();
		let main = thread_3tuple("main");
		let thread = thread_3tuple(THREAD_ROOT);

		assert!(!legacy.starts_with(&prefix));
		assert!(main.starts_with(&prefix));
		assert!(thread.starts_with(&prefix));
	}
}

#[test]
fn packing_keeps_every_user_on_a_shared_event() {
	let receipt = |receipt_type: &str, user: &str| {
		Raw::<AnySyncEphemeralRoomEvent>::from_json(
			serde_json::value::to_raw_value(&json!({
				"type": "m.receipt",
				"content": {"$shared": {receipt_type: {user: {"ts": 1}}}},
			}))
			.unwrap(),
		)
	};

	let packed = pack_receipts_fallible(
		[
			receipt("m.read", "@a:example.com"),
			receipt("m.read", "@b:example.com"),
			receipt("m.read.private", "@c:example.com"),
		]
		.into_iter(),
	)
	.unwrap()
	.deserialize()
	.unwrap();

	let shared = &packed.content.0[&owned_event_id!("$shared")];
	let readers = |receipt_type: ReceiptType| -> Vec<&str> {
		shared
			.get(&receipt_type)
			.into_iter()
			.flat_map(BTreeMap::keys)
			.map(AsRef::as_ref)
			.collect()
	};

	assert_eq!(readers(ReceiptType::Read), ["@a:example.com", "@b:example.com"]);
	assert_eq!(readers(ReceiptType::ReadPrivate), ["@c:example.com"]);
}

/// A client marker waits while an earlier writer holds the user's counters
/// past its read, then sweeps the thread row that writer committed.
///
/// Its announcement is the one sync carries.
#[tokio::test]
async fn a_marker_waits_for_a_writer_holding_the_counters() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let receipts = &services.read_receipt;
	let (room, user) = (room(), user());
	let counters = services
		.pusher
		.lock_counters([(room.to_owned(), user.to_owned())])
		.await;

	let earlier = PrivateRead {
		count: 10,
		thread: &ReceiptThread::Main,
		announce: true,
		..marker(user, room)
	};

	let later = receipts.private_read_set(PrivateRead {
		count: 20,
		announce: true,
		..marker(user, room)
	});

	let announced = OnceLock::new();
	let meanwhile = async {
		assert!(
			receipts
				.private_read_get_count(room, user)
				.await
				.is_err(),
			"the later one waits"
		);

		let (txn, marked) = receipts
			.stage_private_read(services.db.txn(), earlier, &counters)
			.await;

		txn.execute();

		let Marked::Advanced(Some(version)) = marked else {
			panic!("the earlier write announces");
		};

		announced.set(*version).ok();
		drop(counters);
	};

	assert!(released_after((), meanwhile, later).await, "the later write advances");

	let threaded = services.db["roomuserid_privateread"]
		.qry(&(room, user, "main"))
		.await;

	let earlier_version = *announced.get().expect("announced");
	let (position, _) = receipts
		.private_read_get_count(room, user)
		.await?;

	let gate = receipts.last_privateread_update(user, room).await;
	let (announced_position, _) = receipts
		.private_read_sync_get_count(room, user)
		.await?;

	let threaded_snapshot = services.db["roomuserid_privatereadsync"]
		.qry(&(room, user, "main"))
		.await;

	assert_eq!(position, 20, "the later marker");
	assert!(threaded.is_err(), "the thread row is swept after it was written");
	assert!(gate > earlier_version, "the later announcement is the one sync carries");
	assert_eq!(announced_position, 20, "sync's snapshot holds the later marker");
	assert!(threaded_snapshot.is_err(), "and drops the earlier thread's");

	Ok(())
}

/// A client marker behind one written while it waited is refused, and stays
/// unannounced.
///
/// The earlier writer is unannounced, as an append's marker is, so the sync
/// gate stays where it was.
#[tokio::test]
async fn a_marker_behind_a_write_made_while_it_waited_is_refused() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let receipts = &services.read_receipt;
	let (room, user) = (room(), user());
	let gate = receipts.last_privateread_update(user, room).await;
	let counters = services
		.pusher
		.lock_counters([(room.to_owned(), user.to_owned())])
		.await;

	let earlier = PrivateRead { count: 30, ..marker(user, room) };
	let later = receipts.private_read_set(PrivateRead {
		count: 20,
		announce: true,
		..marker(user, room)
	});

	let meanwhile = async {
		let (txn, _) = receipts
			.stage_private_read(services.db.txn(), earlier, &counters)
			.await;

		txn.execute();
		drop(counters);
	};

	let refused = !released_after((), meanwhile, later).await;
	let (position, _) = receipts
		.private_read_get_count(room, user)
		.await?;

	assert!(refused, "the later write is refused");
	assert_eq!(position, 30, "the earlier marker");
	assert_eq!(receipts.last_privateread_update(user, room).await, gate, "nothing announced");

	Ok(())
}

/// An unannounced unthreaded marker at count zero, for a test to adjust.
fn marker<'a>(user: &'a UserId, room: &'a RoomId) -> PrivateRead<'a> {
	PrivateRead {
		room_id: room,
		user_id: user,
		count: 0,
		ts: MilliSecondsSinceUnixEpoch::now(),
		thread: &ReceiptThread::Unthreaded,
		announce: false,
	}
}
