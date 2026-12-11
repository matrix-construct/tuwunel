//! Data a foreign database left in a shape this server does not read.
//!
//! Conduit leaves events without their room and last-read markers in the
//! highlight-count column, and other origins leave threaded receipts whose keys
//! omit their thread, private read markers at backfilled positions, redactions
//! unrecorded, and moderation and token expiries in columns of their own.

use std::collections::BTreeMap;

use futures::TryStreamExt;
use ruma::{
	DeviceId, EventId, MilliSecondsSinceUnixEpoch, RoomId, UserId, device_id, event_id,
	events::receipt::{ReceiptEvent, ReceiptEventContent, ReceiptThread},
	room_id, uint, user_id,
};
use serde_json::{Value, json};
use tuwunel_core::{Err, Result, config::Figment, itertools::Itertools, utils::TryReadyExt};
use tuwunel_database::{Json, KeyBuf, deserialize_from_slice, serialize_key};

use super::{count, present, room_pdu_id, run, seed_room_state, store, walk};
use crate::{
	Services,
	integrity::{
		Report,
		moderation::{Finding as Moderation, entry as moderation_entry, finding as judge},
		token_expiry::{Token, classify as classify_token},
	},
	migrations::{
		FIX_PDU_MISSING_ROOM_ID, FIX_READRECEIPT_DUPLICATES, SPLIT_CONDUIT_HIGHLIGHT, fresh,
		marker_present, markers::remove as remove_marker, migrate, redactions,
		rekey_threaded_receipts, remove_backfilled_private_reads,
	},
	rooms::read_receipt::PrivateRead,
	test_utils::{Warnings, fixture, pdu_id, pdu_json, with_field},
};

const EXPIRES: u64 = 1_700_000_000;

type TokenValue<'a> = (&'a UserId, &'a DeviceId, Option<u64>);

#[tokio::test]
async fn pdu_room_ids_repair_clears_the_finding() -> Result {
	let config = Figment::new().merge(("admin.room.create", false));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (pdus, outliers) = (&services.db["pduid_pdu"], &services.db["eventid_outlierpdu"]);
	let room = room_id!("!room:localhost");
	let create = event_id!("$Rqnc-F-dvnEYJTyHq_iKxU2bZ1CI92-kuZq3a5lr5Zg");
	let rootless = |kind: &str| Json(json!({ "type": kind, "content": {} }));
	let room_of =
		|pdu: &[u8]| serde_json::from_slice(pdu).map(|pdu: Value| pdu["room_id"].clone());

	fresh(services).await?;
	services.db["roomid_shortroomid"].insert(room.as_bytes(), 1_u64.to_be_bytes());
	pdus.raw_put(pdu_id(1), rootless("m.room.message"));
	pdus.raw_put(room_pdu_id(2, 1), rootless("m.room.message"));
	pdus.insert(&pdu_id(2), b"not json");
	pdus.raw_put(pdu_id(3), Json(json!({ "room_id": room })));
	outliers.raw_put(create.as_bytes(), rootless("m.room.create"));
	outliers.raw_put(b"$message:localhost", rootless("m.room.message"));
	outliers.insert(b"$junk:localhost", b"not json");

	let summary = run(services, "pdu-room-ids").await?;

	assert_eq!(summary.counts.get("missing-room-id"), Some(&2));
	assert_eq!(summary.counts.get("unresolved-room"), Some(&2));
	assert_eq!(summary.counts.get("unparsable-event"), Some(&1));
	assert_eq!(summary.findings(), 5);

	remove_marker(&services.db, FIX_PDU_MISSING_ROOM_ID)?;
	migrate(services, false).await?;

	let summary = run(services, "pdu-room-ids").await?;

	assert_eq!(summary.counts.get("unresolved-room"), Some(&2));
	assert_eq!(summary.counts.get("unparsable-event"), Some(&1));
	assert_eq!(summary.findings(), 3);
	assert_eq!(room_of(&pdus.get(&pdu_id(1)).await?)?, room.as_str());
	assert_eq!(
		room_of(&outliers.get(create.as_bytes()).await?)?,
		"!Rqnc-F-dvnEYJTyHq_iKxU2bZ1CI92-kuZq3a5lr5Zg"
	);

	Ok(())
}

#[tokio::test]
async fn highlight_keys_repair_clears_the_finding() -> Result {
	let config = Figment::new().merge(("admin.room.create", false));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let highlight = &services.db["userroomid_highlightcount"];
	let lastread = &services.db["roomuserid_lastnotificationread"];
	let room_keyed = b"!room:localhost\xFF@alice:localhost";
	let user_keyed = b"@alice:localhost\xFF!room:localhost";
	let below = b" stray";

	fresh(services).await?;
	highlight.insert(room_keyed.as_slice(), 5_u64.to_be_bytes());
	highlight.insert(user_keyed.as_slice(), 3_u64.to_be_bytes());
	highlight.insert(below.as_slice(), 1_u64.to_be_bytes());

	assert_eq!(count(services, "highlight-keys").await?, 1);

	remove_marker(&services.db, SPLIT_CONDUIT_HIGHLIGHT)?;
	migrate(services, false).await?;

	assert_eq!(count(services, "highlight-keys").await?, 0);
	assert_eq!(&*lastread.get(room_keyed.as_slice()).await?, 5_u64.to_be_bytes().as_slice());
	assert!(!present(highlight, room_keyed).await);
	assert!(present(highlight, user_keyed).await);
	assert!(present(highlight, below).await);
	assert!(!present(lastread, below).await);

	Ok(())
}

#[tokio::test]
async fn read_receipts_report_a_thread_outside_the_key() -> Result {
	let config = Figment::new().merge(("admin.room.create", false));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let receipts = &services.db["readreceiptid_readreceipt"];
	let room = room_id!("!room:localhost");
	let (alice, bob) = (user_id!("@alice:localhost"), user_id!("@bob:localhost"));
	let kindless = |count: u64| serialize_key((room, count, alice));
	let keyed = serialize_key((room, 5_u64, alice, "main"))?;
	let empty_thread = serialize_key((room, 8_u64, bob))?;
	let seeded =
		[(1, None), (2, Some("main")), (3, None), (4, Some("$root:localhost")), (7, None)];

	fresh(services).await?;
	receipts.insert(&kindless(6)?, b"not json");
	receipts.raw_put(keyed, Json(receipt("$main:localhost", alice, Some("main"))));
	receipts.raw_put(empty_thread, Json(receipt("$event:localhost", bob, Some(""))));

	for (count, thread) in seeded {
		receipts.raw_put(kindless(count)?, Json(receipt("$event:localhost", alice, thread)));
	}

	let summary = run(services, "read-receipts").await?;

	assert_eq!(summary.counts.get("unkeyed-thread"), Some(&2));
	assert_eq!(summary.counts.get("repeated-receipt"), Some(&1));
	assert_eq!(summary.findings(), 3);

	remove_marker(&services.db, FIX_READRECEIPT_DUPLICATES)?;
	migrate(services, false).await?;

	let summary = run(services, "read-receipts").await?;

	assert_eq!(summary.counts.get("unkeyed-thread"), Some(&2));
	assert_eq!(summary.findings(), 2);
	assert!(!present(receipts, &kindless(7)?).await);
	assert!(present(receipts, &kindless(2)?).await);
	assert!(present(receipts, &kindless(4)?).await);

	Ok(())
}

fn receipt(event: &str, user: &UserId, thread: Option<&str>) -> Value {
	let receipt = match thread {
		| Some(thread) => json!({ "ts": 1, "thread_id": thread }),
		| None => json!({ "ts": 1 }),
	};

	json!({
		"content": { event: { "m.read": { user.as_str(): receipt } } },
		"room_id": "!room:localhost",
		"type": "m.receipt",
	})
}

#[tokio::test]
async fn read_receipts_repair_keys_a_thread_from_the_receipt() -> Result {
	let config = Figment::new().merge(("admin.room.create", false));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let receipts = &services.db["readreceiptid_readreceipt"];
	let room = room_id!("!room:localhost");
	let (alice, bob) = (user_id!("@alice:localhost"), user_id!("@bob:localhost"));
	let unparsable = b"!room:localhost\xFFshort";
	let kindless = |count: u64, user: &UserId| serialize_key((room, count, user));
	let stored = |event, user, thread| serde_json::to_vec(&receipt(event, user, thread));
	let unthreaded = stored("$one:localhost", alice, None)?;
	let main = stored("$two:localhost", alice, Some("main"))?;
	let thread = stored("$three:localhost", bob, Some("$root:localhost"))?;

	fresh(services).await?;
	receipts.insert(&kindless(1, alice)?, &unthreaded);
	receipts.insert(&kindless(2, alice)?, &main);
	receipts.insert(&kindless(3, bob)?, &thread);
	receipts.insert(unparsable.as_slice(), []);

	remove_marker(&services.db, rekey_threaded_receipts::MARKER)?;

	let warnings = Warnings::capture();

	migrate(services, false).await?;

	let keyed_main = receipts
		.get(&serialize_key((room, 2_u64, alice, "main"))?)
		.await?;

	let keyed_thread = receipts
		.get(&serialize_key((room, 3_u64, bob, "$root:localhost"))?)
		.await?;

	assert_eq!(count(services, "read-receipts").await?, 1);
	assert_eq!(&*keyed_main, main.as_slice());
	assert_eq!(&*keyed_thread, thread.as_slice());
	assert!(!present(receipts, &kindless(2, alice)?).await);
	assert!(!present(receipts, &kindless(3, bob)?).await);
	assert!(present(receipts, &kindless(1, alice)?).await);
	assert!(present(receipts, unparsable).await);
	assert!(marker_present(services, rekey_threaded_receipts::MARKER).await?);
	assert!(warnings.warned("key", r"!room:localhost\xffshort"));

	Ok(())
}

#[tokio::test]
async fn keyed_thread_receipt_survives_an_unthreaded_receipt() -> Result {
	let config = Figment::new().merge(("admin.room.create", false));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let receipts = &services.db["readreceiptid_readreceipt"];
	let room = room_id!("!room:localhost");
	let alice = user_id!("@alice:localhost");
	let root = "$root:localhost";
	let seeded = [
		(1_u64, "$img:localhost", None),
		(2, "$main:localhost", Some("main")),
		(3, "$reply:localhost", Some(root)),
	];

	fresh(services).await?;

	for (count, event, thread) in seeded {
		receipts
			.raw_put(serialize_key((room, count, alice))?, Json(receipt(event, alice, thread)));
	}

	remove_marker(&services.db, rekey_threaded_receipts::MARKER)?;
	migrate(services, false).await?;

	for (event, thread) in [("$later:localhost", None), ("$reply2:localhost", Some(root))] {
		let event: ReceiptEvent = serde_json::from_value(receipt(event, alice, thread))?;

		assert!(
			services
				.read_receipt
				.readreceipt_update(alice, room, &event)
				.await
		);
	}

	let served: Vec<ReceiptEventContent> = services
		.read_receipt
		.readreceipts_since_fallible(room, 0, None)
		.ready_try_filter_map(|(user, _, event)| {
			let content = user.eq(alice).then(|| event.get_field("content"));

			content
				.transpose()
				.map(Option::flatten)
				.map_err(Into::into)
		})
		.try_collect()
		.await?;

	let marks: Vec<_> = served
		.iter()
		.flat_map(|content| content.iter())
		.flat_map(|(event_id, by_type)| {
			by_type
				.values()
				.flat_map(BTreeMap::values)
				.map(move |receipt| (event_id.as_str(), receipt.thread.as_str()))
		})
		.sorted()
		.collect();

	assert_eq!(marks, [
		("$later:localhost", None),
		("$main:localhost", Some("main")),
		("$reply2:localhost", Some(root)),
	]);

	Ok(())
}

#[tokio::test]
async fn unrecorded_redactions_report_a_redaction_without_canonical_json() -> Result {
	let config = Figment::new().merge(("admin.room.create", false));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!room:localhost");
	let alice = user_id!("@alice:localhost");
	let (target, redaction) = (event_id!("$target:localhost"), event_id!("$redaction:localhost"));
	let create = json!({ "creator": alice, "room_version": "10" });
	let state = [(1, event_id!("$create:localhost"), "m.room.create", "", create)];

	// Canonical JSON has no floats, so the redaction cannot be recorded as it is.
	let redacts = pdu_json(redaction, room, alice, "m.room.redaction", &json!({ "n": 1.5 }));
	let redacts = with_field(redacts, "redacts", json!(target));
	let emptied = pdu_json(target, room, alice, "m.room.message", &json!({}));

	fresh(services).await?;
	services.db["global"].insert("unembed_unsigned_info", []);
	seed_room_state(services, room, alice, &state).await?;

	let shortroomid = services.short.get_shortroomid(room).await?;

	store(services, shortroomid, 2, target, &emptied);
	store(services, shortroomid, 3, redaction, &redacts);

	let summary = walk(services, "unrecorded-redactions").await?;

	assert_eq!(summary.counts.get("undecidable-redaction"), Some(&1));
	assert_eq!(summary.findings(), 1);

	Ok(())
}

#[tokio::test]
async fn unrecorded_redactions_repair_clears_the_finding() -> Result {
	let config = Figment::new().merge(("admin.room.create", false));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, unknown) = (room_id!("!room:localhost"), room_id!("!unknown:localhost"));
	let alice = user_id!("@alice:localhost");
	let target = event_id!("$target:localhost");
	let (redaction, stray) = (event_id!("$redaction:localhost"), event_id!("$stray:localhost"));
	let create = json!({ "creator": alice, "room_version": "10" });
	let state = [(1, event_id!("$create:localhost"), "m.room.create", "", create)];
	let redacts = |id: &EventId, room: &RoomId| {
		let pdu = pdu_json(id, room, alice, "m.room.redaction", &json!({}));

		with_field(pdu, "redacts", json!(target))
	};

	fresh(services).await?;
	services.db["global"].insert("unembed_unsigned_info", []);
	seed_room_state(services, room, alice, &state).await?;

	let shortroomid = services.short.get_shortroomid(room).await?;
	let unknown_short = services
		.short
		.get_or_create_shortroomid(unknown)
		.await?;

	let emptied = pdu_json(target, room, alice, "m.room.message", &json!({}));

	store(services, shortroomid, 2, target, &emptied);
	store(services, shortroomid, 3, redaction, &redacts(redaction, room));
	store(services, unknown_short, 1, stray, &redacts(stray, unknown));
	services.db["pduid_pdu"]
		.raw_put(room_pdu_id(shortroomid, 4), Json(json!({ "type": "m.room.redaction" })));

	let summary = walk(services, "unrecorded-redactions").await?;

	assert_eq!(summary.counts.get("unrecorded-redaction"), Some(&1));
	assert_eq!(summary.counts.get("unparsable-redaction"), Some(&1));
	assert_eq!(summary.counts.get("unknown-room-version"), Some(&1));
	assert_eq!(summary.findings(), 3);

	remove_marker(&services.db, redactions::MARKER)?;
	migrate(services, false).await?;

	let summary = walk(services, "unrecorded-redactions").await?;
	let restored = services
		.timeline
		.get_pdu_json_from_id(&room_pdu_id(shortroomid, 2))
		.await?;

	assert_eq!(summary.counts.get("unparsable-redaction"), Some(&1));
	assert_eq!(summary.counts.get("unknown-room-version"), Some(&1));
	assert_eq!(summary.findings(), 2);
	assert_eq!(
		serde_json::to_value(restored)?["unsigned"]["redacted_because"]["event_id"],
		redaction.as_str()
	);

	Ok(())
}

#[tokio::test]
async fn unrecorded_redactions_read_a_target_as_the_repair_does() -> Result {
	let config = Figment::new().merge(("admin.room.create", false));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!room:localhost");
	let alice = user_id!("@alice:localhost");
	let (target, redaction) = (event_id!("$target:localhost"), event_id!("$redaction:localhost"));
	let create = json!({ "creator": alice, "room_version": "10" });
	let state = [(1, event_id!("$create:localhost"), "m.room.create", "", create)];
	let redacts = pdu_json(redaction, room, alice, "m.room.redaction", &json!({}));
	let redacts = with_field(redacts, "redacts", json!(target));
	let emptied = pdu_json(target, room, alice, "m.room.message", &json!({}));

	// Both builds of the repair's decoder read the event and ignore what follows it.
	let trailing = [serde_json::to_vec(&emptied)?.as_slice(), b"junk"].concat();

	fresh(services).await?;
	services.db["global"].insert("unembed_unsigned_info", []);
	seed_room_state(services, room, alice, &state).await?;

	let shortroomid = services.short.get_shortroomid(room).await?;

	store(services, shortroomid, 2, target, &emptied);
	store(services, shortroomid, 3, redaction, &redacts);
	services.db["pduid_pdu"].insert(&room_pdu_id(shortroomid, 2), trailing);

	let summary = walk(services, "unrecorded-redactions").await?;

	assert_eq!(summary.counts.get("unrecorded-redaction"), Some(&1));
	assert_eq!(summary.findings(), 1);

	remove_marker(&services.db, redactions::MARKER)?;
	migrate(services, false).await?;

	let summary = walk(services, "unrecorded-redactions").await?;
	let restored = services
		.timeline
		.get_pdu_json_from_id(&room_pdu_id(shortroomid, 2))
		.await?;

	assert_eq!(summary.findings(), 0);
	assert_eq!(
		serde_json::to_value(restored)?["unsigned"]["redacted_because"]["event_id"],
		redaction.as_str()
	);

	Ok(())
}

#[test]
fn moderation_entries_classify_against_their_copy() -> Result {
	let fallback = user_id!("@import:localhost");
	let active = br#"{"suspended":true,"suspended_at":1700000000000,"suspended_by":"@mod:example.org","reason":"spam"}"#;
	let classify = |value: &[u8], current: Option<&[u8]>| {
		moderation_entry(b"@alice:localhost", value, fallback)
			.and_then(|entry| judge("userid_suspension", entry, current))
	};

	let kind = |value: &[u8], current: Option<&[u8]>| {
		classify(value, current)
			.as_ref()
			.map(Moderation::kind)
	};

	let Some(Moderation::Uncopied { moderation, .. }) = classify(active, None) else {
		return Err!("an active entry with no copy is uncopied");
	};

	let copied = serde_json::to_vec(&moderation)?;

	assert_eq!(u64::from(moderation.when.get()), 1_700_000_000_000);
	assert_eq!(moderation.by.as_str(), "@mod:example.org");
	assert_eq!(kind(active, Some(&copied)), None);
	assert_eq!(kind(active, Some(b"{}")), Some("uncopied-entry"));
	assert_eq!(kind(b"not json", None), Some("unparsable-entry"));
	assert_eq!(
		kind(br#"{"suspended":false,"suspended_at":1,"suspended_by":"@a:b.c"}"#, None),
		None
	);

	let unparsable_actor =
		br#"{"suspended":true,"suspended_at":1,"suspended_by":"not-a-user-id"}"#;

	let Some(Moderation::Uncopied { moderation, .. }) = classify(unparsable_actor, None) else {
		return Err!("an entry with an unparsable actor is still copied");
	};

	assert_eq!(moderation.by, fallback);

	Ok(())
}

#[test]
fn foreign_token_values_read_as_non_expiring() -> Result {
	let (foreign, past) = (foreign_token()?, native_token(Some(1))?);
	let (owner, device, carried): TokenValue<'_> = deserialize_from_slice(&foreign)?;

	assert_eq!(owner, "@alice:localhost");
	assert_eq!(device, "AAAAAAAAAA");
	assert_eq!(carried, None, "a row without the tail must read as non-expiring");

	let (.., carried): TokenValue<'_> = deserialize_from_slice(&past)?;

	assert_eq!(carried, Some(1), "an expiry already past is carried, not clamped");

	Ok(())
}

fn foreign_token() -> Result<KeyBuf> {
	serialize_key((user_id!("@alice:localhost"), device_id!("AAAAAAAAAA")))
}

fn native_token(expires: Option<u64>) -> Result<KeyBuf> {
	serialize_key((user_id!("@alice:localhost"), device_id!("AAAAAAAAAA"), expires))
}

#[test]
fn token_values_classify_against_the_recorded_expiry() -> Result {
	let classify = |stored: &[u8], expires: u64| classify_token("token", stored, expires);

	let Token::Adoptable(held) = classify(&foreign_token()?, EXPIRES) else {
		return Err!("a foreign value is adoptable");
	};

	assert_eq!((held.token.as_str(), held.user_id.as_str()), ("token", "@alice:localhost"));
	assert_eq!(held.device_id, "AAAAAAAAAA");
	assert!(matches!(classify(&native_token(Some(EXPIRES))?, EXPIRES), Token::Adopted(_)));

	// A token issued after the import must never be given a stale expiry.
	assert!(matches!(classify(&native_token(None)?, EXPIRES), Token::Kept));
	assert!(matches!(classify(&native_token(Some(1))?, EXPIRES), Token::Kept));

	// The expiry's own bytes can hold a separator.
	let separated = 0x00FF_00FF_u64;

	assert!(matches!(
		classify(&native_token(Some(separated))?, separated),
		Token::Adopted(_)
	));

	// A release build reads an expiry from its first eight bytes and a value with
	// no separator as an empty device, so both passes do too.
	let extra = [native_token(Some(EXPIRES))?.as_slice(), b"\xFFjunk"].concat();
	let short = [native_token(None)?.as_slice(), b"\x01\x02"].concat();
	let led = [native_token(None)?.as_slice(), b"\xFF\x01"].concat();

	assert!(matches!(classify(&extra, EXPIRES), Token::Adopted(_)));
	assert!(matches!(classify(&led, EXPIRES), Token::Kept));
	assert!(matches!(classify(b"@alice:localhost", EXPIRES), Token::Kept));
	assert!(matches!(classify(&short, EXPIRES), Token::UnparsableValue));
	assert!(matches!(classify(b"not a user\xFFAAAAAAAAAA", EXPIRES), Token::UnparsableValue));

	Ok(())
}

#[tokio::test]
async fn private_reads_report_a_backfilled_position() -> Result {
	let config = Figment::new().merge(("admin.room.create", false));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	fresh(services).await?;
	seed_private_reads(services)?;

	let summary = run(services, "private-reads").await?;

	assert_eq!(summary.counts.get("backfilled-position"), Some(&2));
	assert_eq!(summary.counts.get("unparsable-value"), Some(&1));
	assert_eq!(summary.findings(), 3);

	Ok(())
}

#[tokio::test]
async fn private_reads_repair_clears_the_finding() -> Result {
	let config = Figment::new().merge(("admin.room.create", false));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let reads = &services.db["roomuserid_privateread"];
	let room = room_id!("!room:localhost");
	let alice = user_id!("@alice:localhost");
	let key = |user: &UserId| serialize_key((room, user));
	let carol = serialize_key((room, user_id!("@carol:localhost"), "main"))?;
	let kept = [
		user_id!("@bob:localhost"),
		user_id!("@dave:localhost"),
		user_id!("@erin:localhost"),
		user_id!("@frank:localhost"),
	];

	let read = PrivateRead {
		room_id: room,
		user_id: alice,
		count: 7,
		ts: MilliSecondsSinceUnixEpoch(uint!(1)),
		thread: &ReceiptThread::Unthreaded,
		announce: false,
	};

	fresh(services).await?;
	seed_private_reads(services)?;
	remove_marker(&services.db, remove_backfilled_private_reads::MARKER)?;

	let warnings = Warnings::capture();

	migrate(services, false).await?;

	assert_eq!(count(services, "private-reads").await?, 1);
	assert!(!present(reads, &key(alice)?).await);
	assert!(!present(reads, &carol).await);
	assert!(marker_present(services, remove_backfilled_private_reads::MARKER).await?);
	assert!(warnings.warned("key", r"!room:localhost\xff@dave:localhost"));

	for user in kept {
		assert!(present(reads, &key(user)?).await, "{user} keeps its marker");
	}

	let advanced = services.read_receipt.private_read_set(read).await;
	let marker = services
		.read_receipt
		.private_read_get_count(room, alice)
		.await?;

	assert!(advanced, "the next marker is taken");
	assert_eq!(marker, (7, Some(1)));

	Ok(())
}

/// Stores a private read marker of each shape the walk tells apart.
///
/// Alice's holds backfilled count -5 as the origin stores it, carol's exactly 2^63
/// under a thread's key, and dave's is too short to read. The other three lie in
/// the range this server assigns, zero through 2^63 - 1, erin's and frank's at
/// its ends.
fn seed_private_reads(services: &Services) -> Result {
	let reads = &services.db["roomuserid_privateread"];
	let room = room_id!("!room:localhost");
	let key = |user: &UserId| serialize_key((room, user));

	reads.insert(&key(user_id!("@alice:localhost"))?, (u64::MAX - 4).to_be_bytes());
	reads.put((room, user_id!("@bob:localhost")), (7_u64, 1_u64));
	reads.put((room, user_id!("@carol:localhost"), "main"), (1_u64 << 63, 1_u64));
	reads.insert(&key(user_id!("@dave:localhost"))?, b"\x01");
	reads.insert(&key(user_id!("@erin:localhost"))?, 0_u64.to_be_bytes());
	reads.insert(&key(user_id!("@frank:localhost"))?, (u64::MAX >> 1).to_be_bytes());

	Ok(())
}
