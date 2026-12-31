use std::{
	cell::Cell, collections::BTreeMap, fmt::Debug, iter::repeat_with, ops::RangeInclusive,
};

use futures::{TryStreamExt, future::ready};
use ruma::{RoomId, events::StateEventType, room_id, user_id};
use tuwunel_core::{
	Err, Result,
	config::Figment,
	err,
	utils::{IterStream, ReadyExt, result::NotFound},
};
use tuwunel_database::{Database, Txn, TxnError};
use tuwunel_matrix::EventTypeExt;

use super::{
	Boundary, IDENTITY_LIMIT, Identity, MARKER, Outcome, Reason, SAMPLE_LIMIT, SHAPES, Sample,
	Shape, Status, Uncertain, identity::repair as repair_identities, run, stamp, stands, verify,
};
use crate::{
	Services,
	integrity::{
		find,
		short_ids::{
			check::{Finding, Subject, check, scan},
			identity::{Kind, census as identity_census, consistent},
			references::{References, entries},
		},
	},
	migrations::{
		CLEAR_SERVERNAME_STATUS,
		injectivity::{CACHE_CLEARED, SUPERSEDED, fix, settled_before},
		markers::{
			Marker, get as marker_payload, present as stamped, remove as remove_marker,
			stage as stage_marker, stamp as stamp_marker, storage as marker_storage,
		},
		migrations,
	},
	rooms::manifold::{At, tests::writer::write_rows},
	test_utils::{fixture, open_server, readonly_server},
};

mod manifold;
mod namespace;

type Counts = [u64; SHAPES.len()];
type Contents = BTreeMap<String, Vec<(Vec<u8>, Vec<u8>)>>;

const EVENTS: (&str, &str) = ("eventid_shorteventid", "shorteventid_eventid");
const STATEKEYS: (&str, &str) = ("statekey_shortstatekey", "shortstatekey_statekey");

// Spans several `KEYS_PER_BATCH` deletion batches.
const CACHED: RangeInclusive<u64> = 1000..=1199;

const SPACE: &[u8] = b"!space:example.org";

// What a pass takes as `migrated` on a database whose state has not migrated.
pub(super) const LEGACY: bool = false;

#[tokio::test]
async fn runner_contains_errors_and_honors_only_its_marker() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let db = &fixture.services.db;
	let server = &fixture.services.server;
	let global = &db["global"];
	let calls = Cell::new(0);
	let repair = || {
		calls.set(calls.get() + 1);
		ready(Ok(Outcome::clean()))
	};

	assert_eq!(run(db, repair).await, Some(Outcome::clean()));
	assert_eq!(calls.get(), 1);
	remove_marker(db, MARKER)?;
	calls.set(0);

	for old in [b"".as_slice(), b"declined", b"unknown"] {
		put(db, SUPERSEDED, old).await?;
		assert_eq!(run(db, repair).await, Some(Outcome::clean()));
		remove_marker(db, MARKER)?;
	}

	assert_eq!(calls.get(), 3);
	assert_unstamped(db, MARKER, "new record removed between cases").await;
	put(db, MARKER, b"unknown").await?;
	assert_eq!(run(db, repair).await, Some(Outcome::clean()));
	assert_eq!(calls.get(), 4);
	put(db, MARKER, &Outcome::clean().encode()?).await?;
	assert!(run(db, repair).await.is_none());
	assert_eq!(calls.get(), 4);
	remove_marker(db, MARKER)?;
	let unfinished = Outcome {
		status: Status::Unfinished,
		counts: [1; 15],
		..Outcome::clean()
	};

	assert_eq!(run(db, || ready(Ok(unfinished.clone()))).await, Some(unfinished.clone()));
	assert!(run(db, repair).await.is_none());
	assert_eq!(recorded(db).await?, Some(unfinished));
	assert_eq!(calls.get(), 4);
	remove_marker(db, MARKER)?;

	assert!(
		run(db, || ready(Err!("candidate decode failure")))
			.await
			.is_none()
	);

	assert_unstamped(db, MARKER, "interrupted run remains retryable").await;
	assert!(
		run(db, async || {
			global.get("unavailable_candidate").await?;
			Ok(Outcome::clean())
		})
		.await
		.is_none()
	);

	assert_eq!(stamp(db).await, Some(Outcome::clean()));
	assert_eq!(recorded(db).await?, Some(Outcome::clean()));
	remove_marker(db, MARKER)?;

	assert!(!stands(db, || ready(Err!("family check failure"))).await);
	assert!(!stands(db, || ready(Ok(false))).await);
	assert_unstamped(db, MARKER, "an unsettled check records nothing").await;
	assert!(stands(db, || ready(Ok(true))).await);
	assert_eq!(recorded(db).await?, Some(settled()));

	put(db, MARKER, &Outcome::clean().encode()?).await?;
	let readonly_server = readonly_server(server)?;
	let readonly = Database::open(&readonly_server).await?;

	assert!(Boundary::writable(&readonly).is_none());
	assert!(stands(&readonly, || ready(Ok(false))).await, "a read-only open skips unchecked");
	let secondary_server = open_server(server, "rocksdb.secondary")?;
	let secondary = Database::open(&secondary_server).await?;

	assert!(secondary.engine.is_secondary());
	assert!(run(&secondary, repair).await.is_none());
	assert!(stamp(&secondary).await.is_none());
	assert_eq!(recorded(&secondary).await?, Some(Outcome::clean()));
	assert_eq!(calls.get(), 4);
	let rejected =
		Txn::insert(&readonly["global"], [(b"rejected_readonly", b"value")]).try_execute();

	assert!(matches!(rejected, Err(TxnError::Write(_))));
	assert_absent(&readonly, "global", b"rejected_readonly", "read-only write was rejected")
		.await;

	Ok(())
}

async fn put(db: &Database, marker: &Marker, payload: &[u8]) -> Result {
	let storage = marker_storage(db).await?;

	stage_marker(db, db.txn(), storage, marker, payload)
		.try_execute()
		.map_err(Into::into)
}

async fn assert_unstamped(db: &Database, marker: &Marker, message: &str) {
	assert!(matches!(stamped(db, marker).await, Ok(false)), "{message}");
}

#[tokio::test]
#[tracing::instrument(level = "trace", skip_all)]
async fn ordinary_ladder_repairs_independent_work_and_retains_ambiguity() -> Result {
	let config = Figment::new().merge(("admin.room.create", false));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;

	migrations(services).await?;
	assert_eq!(recorded(db).await?, Some(Outcome::clean()));
	services
		.users
		.create(user_id!("@repair:localhost"), None, None)
		.await?;

	let retained = words(&[0, 201, 103]);

	seed_identity(db, EVENTS, b"$retained:example.org", 103);
	db["shortstatehash_statediff"].insert(&900_u64.to_be_bytes(), &retained);
	db["statehash_shortstatehash"].insert(b"retained", 900_u64.to_be_bytes());

	// An event row names the alias, which a repair keeps before and after the state migrates.
	seed_aliases(db, EVENTS, 105..=105, |_| b"$kept:example.org");
	db["shorteventid_shortstatehash"].insert(&105_u64.to_be_bytes(), 900_u64.to_be_bytes());

	for old in [None, Some(b"declined".as_slice())] {
		remove_marker(db, MARKER)?;
		remove_marker(db, SUPERSEDED)?;
		if let Some(old) = old {
			put(db, SUPERSEDED, old).await?;
		}

		remove_marker(db, CLEAR_SERVERNAME_STATUS)?;
		db["eventid_shorteventid"].insert(b"$safe:example.org", 101_u64.to_be_bytes());
		db["shorteventid_eventid"].remove(&101_u64.to_be_bytes());
		db["shorteventid_eventid"].insert(&102_u64.to_be_bytes(), b"$safe:example.org");
		db["authchainkey_authchain"].insert(&102_u64.to_be_bytes(), 102_u64.to_be_bytes());
		migrations(services).await?;
		assert_payload(db, SUPERSEDED, old.unwrap_or_default()).await?;
		assert_stored(db, "shorteventid_eventid", &101_u64.to_be_bytes(), b"$safe:example.org")
			.await?;

		assert_absent(db, "shorteventid_eventid", &102_u64.to_be_bytes(), "alias deleted").await;
		assert_stored(db, "shortstatehash_statediff", &900_u64.to_be_bytes(), &retained).await?;
		assert_payload(db, CLEAR_SERVERNAME_STATUS, []).await?;
		let outcome = recorded(db)
			.await?
			.expect("recognized final marker");

		assert_eq!(outcome.status, Status::Unfinished);
		assert!(count(&outcome, Shape::EventAlias) > 0, "a referenced event alias remains");

		assert_eq!(
			count(&outcome, Shape::DeclinedMarker),
			0,
			"old markers do not become permanent residue"
		);

		assert!(outcome.valid());
		let record = marker_payload(db, MARKER)
			.await?
			.ok_or_else(|| err!("the record is missing"))?
			.to_vec();

		db["eventid_shorteventid"].insert(b"$later:example.org", 104_u64.to_be_bytes());
		migrations(services).await?;
		assert_payload(db, MARKER, &record).await?;
		assert_absent(
			db,
			"shorteventid_eventid",
			&104_u64.to_be_bytes(),
			"recognized unfinished honestly skips a new population",
		)
		.await;

		db["eventid_shorteventid"].remove(b"$later:example.org");
	}

	seed_identity(db, STATEKEYS, b"m.room.name\xff", 201);
	db["shorteventid_shortstatehash"].remove(&105_u64.to_be_bytes());
	remove_marker(db, MARKER)?;
	migrations(services).await?;
	assert_eq!(
		recorded(db).await?,
		Some(Outcome::clean()),
		"populated ordinary pipeline verifies clean"
	);

	assert_absent(
		db,
		"shorteventid_eventid",
		&105_u64.to_be_bytes(),
		"the alias nothing refers to any more is reclaimed",
	)
	.await;

	assert_stored(db, "shortstatehash_statediff", &900_u64.to_be_bytes(), &retained).await?;

	Ok(())
}

async fn assert_payload(
	db: &Database,
	marker: &Marker,
	expected: impl AsRef<[u8]> + Send,
) -> Result {
	let payload = marker_payload(db, marker).await?;

	assert_eq!(payload.as_deref(), Some(expected.as_ref()), "{marker} payload");
	Ok(())
}

#[tokio::test]
#[tracing::instrument(level = "trace", skip_all)]
async fn settled_databases_are_checked_once_and_legacy_markers_follow_the_record() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;
	let auth_chains = &db["authchainkey_authchain"];
	let event_id = b"$settled:example.org";
	let alias = 102_u64.to_be_bytes();

	seed_identity(db, EVENTS, event_id, 101);
	auth_chains.insert(&alias, alias);
	remove_marker(db, MARKER)?;
	put(db, SUPERSEDED, &[]).await?;
	put(db, CACHE_CLEARED, &[]).await?;
	fix(services).await?;
	assert_eq!(recorded(db).await?, Some(settled()));
	assert_stored(db, "authchainkey_authchain", &alias, alias).await?;

	db["shorteventid_eventid"].insert(&alias, event_id);
	fix(services).await?;
	assert_eq!(recorded(db).await?, Some(settled()));
	assert_stored(db, "shorteventid_eventid", &alias, event_id).await?;

	remove_marker(db, MARKER)?;
	fix(services).await?;
	assert_eq!(recorded(db).await?, Some(Outcome::clean()));
	assert_absent(db, "shorteventid_eventid", &alias, "a disagreeing family is repaired").await;
	assert_absent(db, "authchainkey_authchain", &alias, "the full repair clears the cache").await;

	auth_chains.insert(&alias, alias);
	remove_marker(db, MARKER)?;
	remove_marker(db, CACHE_CLEARED)?;
	fix(services).await?;
	assert_eq!(recorded(db).await?, Some(Outcome::clean()));
	assert_absent(db, "authchainkey_authchain", &alias, "an uncleared cache is repaired").await;
	assert_payload(db, CACHE_CLEARED, []).await?;

	remove_marker(db, SUPERSEDED)?;
	fix(services).await?;
	assert_payload(db, SUPERSEDED, []).await?;

	remove_marker(db, MARKER)?;
	remove_marker(db, SUPERSEDED)?;
	services.server.shutdown()?;
	fix(services).await?;
	assert_unstamped(db, MARKER, "an interrupted repair records no outcome").await;
	assert_unstamped(db, SUPERSEDED, "an interrupted repair stays eligible").await;

	put(db, SUPERSEDED, &[]).await?;
	fix(services).await?;
	assert_unstamped(db, MARKER, "an interrupted check records no outcome").await;

	Ok(())
}

#[tokio::test]
#[tracing::instrument(level = "trace", skip_all)]
async fn family_check_rejects_malformed_mismatched_and_statekey_pairs() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;
	let forward = &db["eventid_shorteventid"];
	let reverse = &db["shorteventid_eventid"];
	let malformed = b"not an event id";
	let event_id = b"$forward:example.org";
	let short = 105_u64.to_be_bytes();

	assert!(consistent(services).await?, "a fresh database agrees");
	seed_identity(db, EVENTS, malformed, 105);
	assert!(!consistent(services).await?, "a malformed pair fails its family");

	forward.remove(malformed);
	forward.insert(event_id, short);
	reverse.insert(&short, b"$reverse:example.org");
	assert!(!consistent(services).await?, "equal counts with different pairs disagree");

	forward.remove(event_id);
	reverse.remove(&short);
	seed_identity(db, STATEKEYS, b"m.room.name\xff", 201);
	assert!(consistent(services).await?, "paired rows agree");
	seed_identity(db, STATEKEYS, b"\xff", 203);
	assert!(consistent(services).await?, "an empty event type is a valid statekey");
	db["shortstatekey_statekey"].insert(&202_u64.to_be_bytes(), b"m.room.topic\xff");
	assert!(!consistent(services).await?, "a statekey disagreement fails");

	Ok(())
}

#[tokio::test]
#[tracing::instrument(level = "trace", skip_all)]
async fn final_verifier_reads_raw_state_and_preserves_uncertainty() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;

	assert_eq!(verify(services, Uncertain::default(), LEGACY).await?, Outcome::clean());
	seed_identity(db, EVENTS, b"$event:example.org", 101);
	seed_identity(db, STATEKEYS, b"m.room.name\xff", 201);
	db["shortstatehash_statediff"].insert(&900_u64.to_be_bytes(), words(&[0, 201, 101]));
	db["statehash_shortstatehash"].insert(b"exposed", 900_u64.to_be_bytes());
	services
		.state_compressor
		.load_shortstatehash_info(900)
		.await?;

	let exposed = words(&[0, 201, 101, 0, 201, 101]);

	db["shortstatehash_statediff"].insert(&900_u64.to_be_bytes(), &exposed);
	let outcome = verify(services, Uncertain::default(), LEGACY).await?;

	assert_eq!(outcome.status, Status::Unfinished);
	assert_eq!(
		count(&outcome, Shape::DiffCollision),
		1,
		"raw diff collision survives a healthy stale compressor cache"
	);

	assert_stored(db, "shortstatehash_statediff", &900_u64.to_be_bytes(), &exposed).await?;

	let cached = services
		.state_compressor
		.stateinfo_cache
		.lock()
		.expect("test cache lock")
		.contains_key(&900);

	assert!(cached, "read-only verification does not clear caches or repair");
	db["shortstatehash_statediff"].remove(&900_u64.to_be_bytes());
	db["statehash_shortstatehash"].remove(b"exposed");
	assert_eq!(verify(services, Uncertain::default(), LEGACY).await?, Outcome::clean());
	let uncertainty = Uncertain {
		states: true,
		collected: true,
		rooms: true,
	};

	let uncertain = verify(services, uncertainty, LEGACY).await?;

	assert_eq!(uncertain.status, Status::Unfinished);
	let residual = [Shape::AffectedState, Shape::UnreachableState, Shape::PurgeResidue]
		.into_iter()
		.all(|shape| count(&uncertain, shape) > 0);

	assert!(
		residual,
		"completed-pass uncertainty cannot be erased by a clean residual census"
	);

	assert!(uncertain.valid());
	Ok(())
}

#[test]
fn reference_framing_is_checked_before_absence() {
	let row = words(&[0, 9, 10, 0, 11, 12]);

	assert_eq!(entries(&row).collect::<Result<Vec<_>>>().unwrap(), [(9, 10), (11, 12)]);
	for malformed in [words(&[0, 0]), words(&[0, 9]), words(&[0, 0, 0, 10]), vec![0; 7]] {
		entries(&malformed)
			.collect::<Result<Vec<_>>>()
			.expect_err("malformed framing cannot prove absence");
	}
}

#[tokio::test]
#[tracing::instrument(level = "trace", skip_all)]
async fn identity_heals_and_cleanup_are_candidate_scoped() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;
	let event_id = |name| format!("${name}:example.org");
	let aliases = [(112_u64, 113_u64, "disagree"), (114, 115, "claimed")];

	db["eventid_shorteventid"].insert(&event_id("dangling"), 101_u64.to_be_bytes());
	db["shorteventid_eventid"].insert(&102_u64.to_be_bytes(), event_id("promote"));
	db["eventid_shorteventid"].insert(&event_id("alias"), 103_u64.to_be_bytes());
	db["shorteventid_eventid"].insert(&103_u64.to_be_bytes(), event_id("alias"));
	db["shorteventid_eventid"].insert(&104_u64.to_be_bytes(), event_id("alias"));
	db["shorteventid_eventid"].insert(&105_u64.to_be_bytes(), event_id("ambiguous"));
	db["shorteventid_eventid"].insert(&106_u64.to_be_bytes(), event_id("ambiguous"));
	db["eventid_shorteventid"].insert(&event_id("other"), 106_u64.to_be_bytes());
	db["eventid_shorteventid"].insert(&event_id("zero"), 0_u64.to_be_bytes());
	db["eventid_shorteventid"].insert(&event_id("double1"), 111_u64.to_be_bytes());
	db["eventid_shorteventid"].insert(&event_id("double2"), 111_u64.to_be_bytes());
	for (loser, winner, name) in aliases {
		db["eventid_shorteventid"].insert(&event_id(name), winner.to_be_bytes());
		db["shorteventid_eventid"].insert(&loser.to_be_bytes(), event_id(name));
		db["shorteventid_eventid"].insert(&winner.to_be_bytes(), event_id(name));
	}

	db["shorteventid_eventid"].insert(&113_u64.to_be_bytes(), event_id("wrong"));
	db["eventid_shorteventid"].insert(&event_id("additional"), 115_u64.to_be_bytes());
	db["statekey_shortstatekey"].insert(b"m.room.name\xff", 202_u64.to_be_bytes());
	db["statekey_shortstatekey"].insert(b"invalid", b"malformed");
	db["shortstatekey_statekey"].insert(&201_u64.to_be_bytes(), b"invalid");
	stamp_marker(db, SUPERSEDED).await?;
	stamp_marker(db, CACHE_CLEARED).await?;
	db["authchainkey_authchain"].insert(&104_u64.to_be_bytes(), 104_u64.to_be_bytes());
	for short in CACHED {
		db["authchainkey_authchain"].insert(&short.to_be_bytes(), short.to_be_bytes());
	}

	let retained_forward = db["statekey_shortstatekey"]
		.get(b"invalid")
		.await?
		.to_vec();

	let retained_reverse = db["shortstatekey_statekey"]
		.get(&201_u64.to_be_bytes())
		.await?
		.to_vec();

	let identities = repair_identities(services, LEGACY).await?;

	assert_stored(db, "shorteventid_eventid", &101_u64.to_be_bytes(), event_id("dangling"))
		.await?;

	assert_stored(db, "eventid_shorteventid", &event_id("promote"), 102_u64.to_be_bytes())
		.await?;

	assert_absent(db, "shorteventid_eventid", &104_u64.to_be_bytes(), "unused alias deleted")
		.await;

	assert_absent(db, "eventid_shorteventid", &event_id("ambiguous"), "all reverse claims count")
		.await;

	assert_absent(db, "shorteventid_eventid", &0_u64.to_be_bytes(), "zero never healed").await;
	assert_stored(db, "statekey_shortstatekey", b"invalid", &retained_forward).await?;
	assert_stored(db, "shortstatekey_statekey", &201_u64.to_be_bytes(), &retained_reverse)
		.await?;

	assert!(identities.statekeys.malformed > 0);
	assert_stored(db, "shortstatekey_statekey", &202_u64.to_be_bytes(), b"m.room.name\xff")
		.await?;

	assert_absent(
		db,
		"shorteventid_eventid",
		&111_u64.to_be_bytes(),
		"ambiguous forward claim never healed",
	)
	.await;

	for (loser, _, name) in aliases {
		assert_stored(db, "shorteventid_eventid", &loser.to_be_bytes(), event_id(name)).await?;
	}

	assert!(
		identities
			.events
			.candidates
			.iter()
			.any(|candidate| candidate.short == 105)
	);

	assert_absent(
		db,
		"authchainkey_authchain",
		&104_u64.to_be_bytes(),
		"old-stamped cache cleared",
	)
	.await;

	for short in CACHED {
		assert_absent(
			db,
			"authchainkey_authchain",
			&short.to_be_bytes(),
			"every deletion batch cleared",
		)
		.await;
	}

	assert_unstamped(db, MARKER, "partial repair does not stamp").await;

	Ok(())
}

#[tokio::test]
#[tracing::instrument(level = "trace", skip_all)]
async fn each_alias_residence_protects_its_reverse_row() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;
	let event_id = |short: u64| format!("$residence{short}:example.org");
	let statekey = |short: u64| {
		[b"m.room.member\xff".as_slice(), format!("@{short}:example.org").as_bytes()].concat()
	};

	seed_aliases(db, EVENTS, 301..=307, event_id);
	seed_aliases(db, STATEKEYS, 501..=502, statekey);
	db["shortstatehash_statediff"]
		.insert(&701_u64.to_be_bytes(), words(&[0, 501, 301, 0, 502, 302]));

	db["shorteventid_shortstatehash"].insert(&303_u64.to_be_bytes(), 701_u64.to_be_bytes());
	let relation = relation_key();

	db["relatesto_typed"].insert(&relation, 304_u64.to_be_bytes());
	db["authchainkey_authchain"].insert(&305_u64.to_be_bytes(), 306_u64.to_be_bytes());
	let identities = identity_census(services).await?;
	let references = References::census(services, &identities).await?;

	assert!(references.events.contains(&305));
	assert!(references.events.contains(&306));
	let identities = repair_identities(services, LEGACY).await?;

	for short in 301_u64..=304 {
		assert_stored(db, "shorteventid_eventid", &short.to_be_bytes(), event_id(short)).await?;
	}

	for short in 305_u64..=307 {
		assert_absent(
			db,
			"shorteventid_eventid",
			&short.to_be_bytes(),
			"cache refs durably removed or alias unused",
		)
		.await;
	}

	for short in 501_u64..=502 {
		assert_stored(db, "shortstatekey_statekey", &short.to_be_bytes(), statekey(short))
			.await?;
	}

	assert!(
		identities
			.events
			.candidates
			.iter()
			.any(|candidate| matches!(candidate.kind, Kind::Alias(_)))
	);

	seed_aliases(db, EVENTS, 308..=310, event_id);
	seed_aliases(db, STATEKEYS, 503..=504, statekey);
	let malformed_key_state = words(&[0, 503, 308]);

	db["shortstatehash_statediff"].insert(b"malformed_hash", &malformed_key_state);
	db["relatesto_typed"].insert(b"malformed_key", 309_u64.to_be_bytes());
	repair_identities(services, LEGACY).await?;
	for short in [308_u64, 309] {
		assert_stored(db, "shorteventid_eventid", &short.to_be_bytes(), event_id(short)).await?;
	}

	assert_absent(
		db,
		"shorteventid_eventid",
		&310_u64.to_be_bytes(),
		"unrelated event alias deleted",
	)
	.await;

	assert_stored(db, "shortstatekey_statekey", &503_u64.to_be_bytes(), statekey(503)).await?;
	assert_absent(
		db,
		"shortstatekey_statekey",
		&504_u64.to_be_bytes(),
		"unrelated statekey alias deleted",
	)
	.await;

	assert_stored(db, "shortstatehash_statediff", b"malformed_hash", &malformed_key_state)
		.await?;

	assert_stored(db, "relatesto_typed", b"malformed_key", 309_u64.to_be_bytes()).await?;
	db["shorteventid_eventid"].insert(&311_u64.to_be_bytes(), event_id(311));
	db["eventid_shorteventid"].insert(&event_id(311), 411_u64.to_be_bytes());
	db["shorteventid_eventid"].insert(&411_u64.to_be_bytes(), event_id(311));
	db["relatesto_typed"].insert(b"malformed", b"malformed");
	let identities = repair_identities(services, LEGACY).await?;
	let references = References::census(services, &identities).await?;

	assert!(!references.event_complete);
	assert!(references.statekey_complete);
	assert_stored(db, "shorteventid_eventid", &311_u64.to_be_bytes(), event_id(311)).await?;

	Ok(())
}

#[test]
fn marker_decode_contract() -> Result {
	let clean = Outcome::clean();
	let bytes = clean.encode()?;

	assert_eq!(Outcome::decode(&bytes), Some(clean));

	let bytes = settled().encode()?;
	let residue = br#"{"version":1,"status":"superseded","counts":[1,0,0,0,0,0,0,0,0,0,0,0,0,0,0],"samples":[],"truncated":false}"#;

	assert_eq!(Outcome::decode(&bytes), Some(settled()));
	assert!(Outcome::decode(residue).is_none());
	Outcome { truncated: true, ..settled() }
		.encode()
		.expect_err("a settlement carries no residue");

	// A legacy decline record must never read as this repair's completion.
	assert_ne!(MARKER.name, SUPERSEDED.name);
	assert!(Outcome::decode(b"").is_none());
	assert!(Outcome::decode(b"declined").is_none());
	assert!(Outcome::decode(br#"{"version":2,"status":"clean","counts":[0,0,0,0,0,0,0,0,0,0,0,0,0,0,0],"samples":[],"truncated":false}"#).is_none());
	assert!(Outcome::decode(br#"{"version":1,"status":"clean"}"#).is_none());

	let sample = Sample {
		shape: Shape::DiffCollision,
		identity: b"state".as_slice().into(),
		reason: Reason::HistoricalState,
	};

	let unfinished = Outcome {
		status: Status::Unfinished,
		counts: [1; 15],
		samples: [sample.clone()].into(),
		truncated: true,
		..Outcome::clean()
	};

	let bytes = unfinished.encode()?;

	assert_eq!(Outcome::decode(&bytes), Some(unfinished.clone()));
	let samples = repeat_with(|| sample.clone())
		.take(SAMPLE_LIMIT + 1)
		.collect();

	let oversampled = Outcome { samples, ..unfinished };

	oversampled
		.encode()
		.expect_err("diagnostic sample cap");

	let samples = [Sample {
		identity: [0; IDENTITY_LIMIT + 1].as_slice().into(),
		..sample
	}]
	.into();

	let oversized = Outcome { samples, ..unfinished };

	oversized
		.encode()
		.expect_err("diagnostic identity byte cap");

	Ok(())
}

#[tokio::test]
#[tracing::instrument(level = "trace", skip_all)]
async fn malformed_forward_value_prefixes_withhold_identity_writes() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;
	let hidden = |short: u64| format!("$hidden{short}:example.org");
	let claimants = [601_u64, 602, 603, 606];
	let aliases = [
		(603_u64, 604_u64, b"$loser:example.org".as_slice()),
		(605, 606, b"$winner:example.org"),
	];

	db["eventid_shorteventid"].insert(b"$dangling:example.org", words(&[601]));
	db["shorteventid_eventid"].insert(&602_u64.to_be_bytes(), b"$promote:example.org");
	for (loser, winner, event_id) in aliases {
		db["eventid_shorteventid"].insert(event_id, words(&[winner]));
		db["shorteventid_eventid"].insert(&winner.to_be_bytes(), event_id);
		db["shorteventid_eventid"].insert(&loser.to_be_bytes(), event_id);
	}

	for short in claimants {
		db["eventid_shorteventid"].insert(&hidden(short), [words(&[short]), vec![99]].concat());
	}

	db["roomid_spacehierarchy"].insert(SPACE, b"cached summary");
	repair_identities(services, LEGACY).await?;
	assert_stored(db, "roomid_spacehierarchy", SPACE, b"cached summary").await?;
	assert_absent(
		db,
		"shorteventid_eventid",
		&601_u64.to_be_bytes(),
		"extra prefix claimant withholds the dangling winner heal",
	)
	.await;

	assert_absent(
		db,
		"eventid_shorteventid",
		b"$promote:example.org",
		"prefix claimant withholds the reverse row promotion",
	)
	.await;

	for (loser, _, event_id) in aliases {
		assert_stored(db, "shorteventid_eventid", &loser.to_be_bytes(), event_id).await?;
	}

	for short in claimants {
		db["eventid_shorteventid"].remove(&hidden(short));
	}

	repair_identities(services, LEGACY).await?;
	assert_absent(db, "roomid_spacehierarchy", SPACE, "admitted heals invalidate summaries")
		.await;

	assert_stored(db, "shorteventid_eventid", &601_u64.to_be_bytes(), b"$dangling:example.org")
		.await?;

	assert_stored(db, "eventid_shorteventid", b"$promote:example.org", 602_u64.to_be_bytes())
		.await?;

	for (loser, ..) in aliases {
		assert_absent(
			db,
			"shorteventid_eventid",
			&loser.to_be_bytes(),
			"unclaimed alias deleted once the prefix claimants are gone",
		)
		.await;
	}

	Ok(())
}

#[tokio::test]
#[tracing::instrument(level = "trace", skip_all)]
async fn stop_request_interrupts_identity_and_reference_scans() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;
	let event_id = |short: u64| format!("$stopped{short}:example.org");

	seed_aliases(db, EVENTS, 801..=801, event_id);
	db["shortstatehash_statediff"].insert(&701_u64.to_be_bytes(), words(&[0, 1, 2]));
	let identities = identity_census(services).await?;

	services.server.shutdown()?;
	assert!(
		interrupted(References::census(services, &identities).await),
		"reference scan honors a stop request"
	);

	assert!(
		interrupted(repair_identities(services, LEGACY).await),
		"stopped repair reports interruption"
	);

	assert_stored(db, "shorteventid_eventid", &801_u64.to_be_bytes(), event_id(801)).await?;
	// With the alias gone no claim scan runs, so only the row scan can observe the stop.
	db["shorteventid_eventid"].remove(&801_u64.to_be_bytes());
	assert!(
		interrupted(identity_census(services).await),
		"identity scan honors a stop request"
	);

	Ok(())
}

#[tokio::test]
#[tracing::instrument(level = "trace", skip_all)]
async fn identity_only_heal_invalidates_space_summaries() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;
	let space = room_id!("!space:example.org");

	let child = StateEventType::SpaceChild.with_state_key("!child:example.org");

	db["eventid_shorteventid"].insert(b"$child:example.org", 31_u64.to_be_bytes());
	write_rows(services, space, At::Chain(41), &[(child, Some(31))]);
	db["roomid_shortstatehash"].insert(space, 41_u64.to_be_bytes());
	db["roomid_spacehierarchy"].insert(space, b"cached summary");
	db["roomid_version"].insert(space, b"1");
	assert_eq!(
		space_child_counts(services, space).await,
		(0, 1),
		"unresolvable child is reported, not listed"
	);

	repair_identities(services, LEGACY).await?;
	assert_absent(db, "roomid_spacehierarchy", space, "heal-only repair clears summaries").await;
	assert_absent(db, "roomid_version", space, "and stored room versions").await;
	assert_stored(db, "shorteventid_eventid", &31_u64.to_be_bytes(), b"$child:example.org")
		.await?;

	assert_eq!(space_child_counts(services, space).await, (1, 0), "healed child is listed");

	Ok(())
}

#[tokio::test]
// clippy before 1.94 counts awaited futures as stack
#[rustversion::attr(
	before(1.94),
	allow(clippy::allow_attributes, clippy::large_stack_frames)
)]
#[tracing::instrument(level = "trace", skip_all)]
async fn check_findings_agree_with_verification_on_seeded_damage() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;
	let statediff = &db["shortstatehash_statediff"];
	let event_id = |short: u64| format!("$agree{short}:example.org");
	let statekey = |short: u64| {
		[b"m.room.member\xff".as_slice(), format!("@{short}:example.org").as_bytes()].concat()
	};

	assert!(agreed(services, &[]).await?.is_empty(), "a fresh database has no findings");

	// Residue alone comes first, while the samples still show the order it records in.
	seed_identity(db, EVENTS, event_id(121).as_bytes(), 121);
	seed_identity(db, STATEKEYS, b"m.room.name\xff", 221);
	statediff.insert(&899_u64.to_be_bytes(), words(&[0, 221, 121]));
	db["pduid_pdu"].insert(&words(&[77, 5]), b"{}");
	db["roomid_shortroomid"].insert(b"!unreadable:example.org", [1, 2, 3]);
	let residue = agreed(services, &[Shape::UnreachableState, Shape::PurgeResidue]).await?;

	let samples = verify(services, Uncertain::default(), LEGACY)
		.await?
		.samples;

	assert!(uncertain(&residue, Shape::PurgeResidue), "purge residue is unproven");
	assert_eq!(
		samples.as_slice(),
		[
			sample(Shape::UnreachableState, &899_u64.to_be_bytes(), Reason::References),
			sample(Shape::PurgeResidue, &77_u64.to_be_bytes(), Reason::Ownership),
			sample(Shape::PurgeResidue, &[], Reason::Ownership),
		],
		"unreachable states, then short room ids, then unproven censuses"
	);

	db["eventid_shorteventid"].insert(&event_id(101), 101_u64.to_be_bytes());
	agreed(services, &[Shape::DanglingWinner]).await?;

	db["shorteventid_eventid"].insert(&102_u64.to_be_bytes(), event_id(102));
	agreed(services, &[Shape::PromotableReverse]).await?;

	seed_aliases(db, EVENTS, 301..=301, event_id);
	seed_aliases(db, STATEKEYS, 501..=501, statekey);
	agreed(services, &[Shape::EventAlias, Shape::StatekeyAlias]).await?;

	db["statekey_shortstatekey"].insert(b"invalid", b"malformed");
	db["shortstatekey_statekey"].insert(&201_u64.to_be_bytes(), b"invalid");
	let malformed = agreed(services, &[Shape::StatekeyAlias]).await?;

	assert!(
		malformed
			.iter()
			.any(|finding| matches!(finding.subject, Subject::Malformed(2))),
		"malformed rows count again census-wide"
	);

	let checked: Vec<Finding> = check(services).try_collect().await?;

	assert_eq!(
		checked.len(),
		malformed.len().saturating_sub(1),
		"a check reports each row once"
	);
	assert!(
		checked
			.iter()
			.all(|finding| !matches!(finding.subject, Subject::Malformed(_))),
		"a check leaves the malformed total out"
	);

	statediff.insert(&900_u64.to_be_bytes(), words(&[0, 211, 111]));
	let orphans = [Shape::StatekeyOrphanEntry, Shape::EventOrphanEntry, Shape::AffectedState];

	agreed(services, &orphans).await?;
	statediff.insert(&901_u64.to_be_bytes(), words(&[0, 501, 301]));
	agreed(services, &[Shape::StatekeyAliasEntry, Shape::EventAliasEntry]).await?;

	statediff.insert(&902_u64.to_be_bytes(), words(&[0, 221, 121, 0, 221, 121]));
	agreed(services, &[Shape::DiffCollision]).await?;

	statediff.insert(&903_u64.to_be_bytes(), [0_u8; 7]);
	let unattributed = agreed(services, &[Shape::AffectedState]).await?;

	assert!(
		unattributed
			.iter()
			.any(|finding| matches!(finding.subject, Subject::Incomplete)),
		"an unattributed state row leaves the state census incomplete"
	);

	assert!(uncertain(&unattributed, Shape::UnreachableState), "unreachability is unproven");
	let plain = verify(services, Uncertain::default(), LEGACY).await?;
	let uncertainty = Uncertain {
		states: true,
		collected: true,
		rooms: true,
	};

	let joined = verify(services, uncertainty, LEGACY).await?;

	for shape in [Shape::UnreachableState, Shape::PurgeResidue] {
		assert_eq!(
			count(&joined, shape),
			count(&plain, shape),
			"{shape:?} counts uncertainty once"
		);
	}

	assert_eq!(
		count(&joined, Shape::AffectedState),
		count(&plain, Shape::AffectedState).saturating_add(1),
		"the repair's state uncertainty counts beside the census's own"
	);

	for shape in [Shape::AuthChainCache, Shape::LiveRoomAlias, Shape::DeclinedMarker] {
		assert_eq!(count(&plain, shape), 0, "{shape:?} has no producer");
	}

	Ok(())
}

fn sample(shape: Shape, identity: &[u8], reason: Reason) -> Sample {
	Sample { shape, identity: identity.into(), reason }
}

#[tokio::test]
#[tracing::instrument(level = "trace", skip_all)]
async fn check_run_writes_nothing() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;
	let check = find("short-ids").expect("the short-id check is registered");

	db["eventid_shorteventid"].insert(b"$dangling:example.org", 101_u64.to_be_bytes());
	seed_aliases(db, EVENTS, 301..=301, |short| format!("$alias{short}:example.org"));
	db["shortstatehash_statediff"].insert(&900_u64.to_be_bytes(), words(&[0, 211, 111]));
	db["pduid_pdu"].insert(&words(&[77, 5]), b"{}");
	db["authchainkey_authchain"].insert(&301_u64.to_be_bytes(), 301_u64.to_be_bytes());
	db["roomid_spacehierarchy"].insert(SPACE, b"cached summary");
	let before = contents(db).await?;
	let findings: Vec<Finding> = scan(services).try_collect().await?;

	assert!(findings.len() > SAMPLE_LIMIT, "the damage is found");
	assert_eq!(contents(db).await?, before, "every column is unchanged");
	assert_unstamped(db, MARKER, "a check run records no outcome").await;
	for marker in [SUPERSEDED, CACHE_CLEARED] {
		assert_unstamped(db, marker, "a check run stamps no legacy marker").await;
	}

	assert!(check.quiescent && !check.runnable(services), "it refuses a writable database");

	Ok(())
}

async fn assert_absent<K>(db: &Database, map: &str, key: &K, message: &str)
where
	K: AsRef<[u8]> + Debug + Sync + ?Sized,
{
	assert!(db[map].get(key).await.is_missing(), "{message}");
}

fn words(values: &[u64]) -> Vec<u8> {
	values
		.iter()
		.copied()
		.flat_map(u64::to_be_bytes)
		.collect()
}

fn seed_identity(db: &Database, (forward, reverse): (&str, &str), id: &[u8], short: u64) {
	db[forward].insert(id, short.to_be_bytes());
	db[reverse].insert(&short.to_be_bytes(), id);
}

async fn assert_stored<K>(
	db: &Database,
	map: &str,
	key: &K,
	expected: impl AsRef<[u8]> + Send,
) -> Result
where
	K: AsRef<[u8]> + Debug + Sync + ?Sized,
{
	let stored = db[map].get(key).await?;

	assert_eq!(stored.as_ref(), expected.as_ref());
	Ok(())
}

fn count(outcome: &Outcome, shape: Shape) -> u64 {
	shape
		.slot()
		.and_then(|slot| outcome.counts.get(slot))
		.copied()
		.expect("every shape has a count slot")
}

async fn recorded(db: &Database) -> Result<Option<Outcome>> {
	let payload = marker_payload(db, MARKER).await?;

	Ok(payload.as_deref().and_then(Outcome::decode))
}

fn settled() -> Outcome {
	Outcome {
		status: Status::Superseded,
		..Outcome::clean()
	}
}

fn seed_aliases<I>(
	db: &Database,
	(forward, reverse): (&str, &str),
	shorts: RangeInclusive<u64>,
	identity: impl Fn(u64) -> I,
) where
	I: AsRef<[u8]>,
{
	for short in shorts {
		let winner = short
			.checked_add(100)
			.expect("fixture short is bounded");

		db[forward].insert(&identity(short), winner.to_be_bytes());
		db[reverse].insert(&winner.to_be_bytes(), identity(short));
		db[reverse].insert(&short.to_be_bytes(), identity(short));
	}
}

fn relation_key() -> Vec<u8> { [words(&[1, 2]), vec![1], words(&[3, 4])].concat() }

fn interrupted<T>(result: Result<T>) -> bool { result.is_err_and(|error| error.is_interrupted()) }

/// Counts the space's child entries that resolve and those reported as failed.
///
/// The pair is `(listed, failed)`; an entry whose short IDs cannot be resolved
/// counts as failed.
async fn space_child_counts(services: &Services, space: &RoomId) -> (usize, usize) {
	services
		.state_accessor
		.room_state_keys_with_ids(space, &StateEventType::SpaceChild)
		.ready_fold((0_usize, 0_usize), |(listed, failed), entry| match entry {
			| Ok(_) => (listed.saturating_add(1), failed),
			| Err(_) => (listed, failed.saturating_add(1)),
		})
		.await
}

/// Folds the check's findings without verification's code and asserts both agree.
///
/// Each finding counts once, or its census count, the first few are the samples,
/// and every shape named must be among the findings.
async fn agreed(services: &Services, shapes: &[Shape]) -> Result<Vec<Finding>> {
	let findings: Vec<Finding> = scan(services).try_collect().await?;
	let counts = findings
		.iter()
		.fold(Outcome::clean().counts, tallied);

	let samples = findings
		.iter()
		.take(SAMPLE_LIMIT)
		.map(sampled)
		.collect();

	let truncated = findings.len().gt(&SAMPLE_LIMIT)
		|| findings
			.iter()
			.any(|finding| weight(finding) > 1 || named(finding).len().gt(&IDENTITY_LIMIT));

	let status = match findings.is_empty() {
		| true => Status::Clean,
		| false => Status::Unfinished,
	};

	let expected = Outcome {
		status,
		counts,
		samples,
		truncated,
		..Outcome::clean()
	};

	assert_eq!(verify(services, Uncertain::default(), LEGACY).await?, expected);
	assert!(findings.iter().all(|finding| weight(finding) > 0), "no finding counts nothing");
	assert!(
		findings
			.iter()
			.skip_while(|finding| !matches!(finding.subject, Subject::Uncertain))
			.all(|finding| matches!(finding.subject, Subject::Uncertain)),
		"uncertain censuses end the stream"
	);

	for shape in shapes {
		assert!(
			findings
				.iter()
				.any(|finding| finding.shape == *shape),
			"{shape:?} found"
		);
	}

	Ok(findings)
}

fn tallied(mut counts: Counts, finding: &Finding) -> Counts {
	let slot = finding
		.shape
		.slot()
		.expect("every shape has a count slot");

	counts[slot] = counts[slot].saturating_add(weight(finding));
	counts
}

fn weight(finding: &Finding) -> u64 {
	match finding.subject {
		| Subject::Malformed(count) => count,
		| _ => 1,
	}
}

fn sampled(finding: &Finding) -> Sample {
	let named = named(finding);
	let identity = named
		.get(..IDENTITY_LIMIT)
		.unwrap_or(&named)
		.into();

	Sample {
		shape: finding.shape,
		identity,
		reason: finding.reason,
	}
}

fn named(finding: &Finding) -> Identity {
	match &finding.subject {
		| Subject::Identity(identity) => identity.clone(),
		| Subject::Short(id) | Subject::State(id) | Subject::Room(id) =>
			id.to_be_bytes().as_slice().into(),
		| Subject::Malformed(_) | Subject::Incomplete | Subject::Uncertain => Identity::new(),
	}
}

fn uncertain(findings: &[Finding], shape: Shape) -> bool {
	findings
		.iter()
		.any(|finding| finding.shape == shape && matches!(finding.subject, Subject::Uncertain))
}

async fn contents(db: &Database) -> Result<Contents> {
	db.iter()
		.try_stream()
		.and_then(async |(&name, map)| {
			let rows = map
				.raw_stream()
				.map_ok(|(key, value)| (key.to_vec(), value.to_vec()))
				.try_collect()
				.await?;

			Ok((name.to_owned(), rows))
		})
		.try_collect()
		.await
}
