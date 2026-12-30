//! Tests what the repair reads of a database whose state has migrated: the event
//! aliases its cells name, and the event family without the state keys.
//!
//! Its state names no short state key, so a repair that still judged that family,
//! or the snapshots the migration left behind, would report rows nothing uses.

use futures::TryStreamExt;
use ruma::room_id;
use tuwunel_core::{Result, config::Figment};

use super::{
	EVENTS, STATEKEYS, Sample, interrupted, relation_key, sample, sampled, seed_aliases,
	seed_identity, words,
};
use crate::{
	integrity::short_ids::{
		Reason, Shape,
		check::{Finding, cell_scan, scan},
		identity::{Family, Kind, census, census_events, consistent, events_consistent},
		references::References,
	},
	rooms::manifold::{At, Change, tests::writer::write_rows},
	test_utils::fixture,
};

#[tokio::test]
async fn cell_census_finds_aliases_in_the_state_maps() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;
	let room_id = room_id!("!r:localhost");
	let side = At::Side { group: 12, position: 12, anchor: 10 };

	// A cell names each of the first two, a relation the third, and nothing the fourth.
	seed_aliases(db, EVENTS, 1..=4, event_id);
	seed_aliases(db, STATEKEYS, 5..=5, statekey);
	write_rows(services, room_id, At::Chain(10), &[change("a", Some(1))]);
	write_rows(services, room_id, side, &[change("b", Some(2))]);
	write_rows(services, room_id, At::Chain(11), &[change("a", None)]);
	db["relatesto_typed"].insert(&relation_key(), 3_u64.to_be_bytes());

	let identities = census(services).await?;
	let cells = References::cell_census(services, &identities).await?;

	assert_eq!(cells.events, [1, 2, 3].into(), "both state maps and the relation are read");
	assert!(cells.event_complete, "an absent cell is no damage");
	assert!(cells.statekeys.is_empty(), "no cell names a state key");
	assert!(!cells.statekey_complete, "so none can clear a state key alias");

	let legacy = References::census(services, &identities).await?;

	assert_eq!(legacy.events, [3].into(), "no snapshot names what the cells name");

	db["roomcellposition_shorteventid"].insert(b"damaged", [1_u8; 5]);

	let damaged = References::cell_census(services, &identities).await?;

	assert!(!damaged.event_complete, "a value of five bytes may name any event");

	Ok(())
}

fn config() -> Figment { Figment::new().merge(("admin.room.create", false)) }

fn event_id(short: u64) -> String { format!("$cell{short}:example.org") }

fn statekey(short: u64) -> Vec<u8> {
	[b"m.room.member\xff".as_slice(), format!("@{short}:example.org").as_bytes()].concat()
}

fn change(state_key: &str, event: Option<u64>) -> Change {
	(("m.room.member".into(), state_key.into()), event)
}

#[tokio::test]
async fn a_stop_request_interrupts_the_cell_census() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room_id = room_id!("!r:localhost");

	seed_aliases(&services.db, EVENTS, 1..=1, event_id);
	write_rows(services, room_id, At::Chain(10), &[change("a", Some(1))]);

	let identities = census_events(services).await?;

	services.server.shutdown()?;

	assert!(
		interrupted(References::cell_census(services, &identities).await),
		"the walk of the cells honors a stop request"
	);

	Ok(())
}

#[tokio::test]
async fn the_event_family_settles_alone() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let events = &services.db["shorteventid_eventid"];
	let statekeys = &services.db["shortstatekey_statekey"];
	let short = 202_u64.to_be_bytes();

	assert!(consistent(services).await?, "a fresh database agrees");
	assert!(events_consistent(services).await?, "and so does its event family");

	statekeys.insert(&short, b"m.room.topic\xff");

	assert!(!consistent(services).await?, "a state key disagreement fails both families");
	assert!(events_consistent(services).await?, "but not the event family alone");

	statekeys.remove(&short);
	events.insert(&short, b"$reverse:example.org");

	assert!(!consistent(services).await?, "an event disagreement fails both families");
	assert!(!events_consistent(services).await?, "and the event family alone");

	Ok(())
}

#[tokio::test]
async fn the_event_census_reads_no_state_keys() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;

	seed_aliases(db, EVENTS, 1..=2, event_id);
	seed_aliases(db, STATEKEYS, 5..=5, statekey);
	db["statekey_shortstatekey"].insert(b"invalid", b"malformed");

	let both = census(services).await?;
	let alone = census_events(services).await?;

	assert_eq!(
		aliases(&both.statekeys),
		[(5, 105)],
		"the full census finds the state key alias"
	);

	assert!(both.statekeys.malformed > 0, "and the malformed state key row");
	assert!(alone.statekeys.candidates.is_empty(), "the event census finds neither");
	assert_eq!(alone.statekeys.malformed, 0, "nor counts the row");

	for (census, events) in [("full", &both.events), ("event", &alone.events)] {
		assert_eq!(
			aliases(events),
			[(1, 101), (2, 102)],
			"the {census} census finds the event aliases"
		);
	}

	Ok(())
}

// Each alias's short id, with the short id its event or state key kept.
fn aliases(family: &Family) -> Vec<(u64, u64)> {
	family
		.candidates
		.iter()
		.filter_map(|candidate| match candidate.kind {
			| Kind::Alias(winner) => Some((candidate.short, winner)),
			| _ => None,
		})
		.collect()
}

#[tokio::test]
async fn the_cell_scan_reports_events_and_rooms_only() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;

	seed_identity(db, EVENTS, event_id(121).as_bytes(), 121);
	seed_identity(db, STATEKEYS, &statekey(221), 221);
	db["shortstatehash_statediff"].insert(&899_u64.to_be_bytes(), words(&[0, 221, 121]));
	seed_aliases(db, EVENTS, 301..=301, event_id);
	seed_aliases(db, STATEKEYS, 501..=501, statekey);
	db["pduid_pdu"].insert(&words(&[77, 5]), b"{}");
	db["roomid_shortroomid"].insert(b"!unreadable:example.org", [1, 2, 3]);

	let legacy: Vec<Finding> = scan(services).try_collect().await?;

	for shape in [Shape::StatekeyAlias, Shape::UnreachableState] {
		let reported = legacy
			.iter()
			.any(|finding| finding.shape == shape);

		assert!(reported, "the legacy scan reports {shape:?}");
	}

	let cells: Vec<Sample> = cell_scan(services)
		.map_ok(|finding| sampled(&finding))
		.try_collect()
		.await?;

	let expected = [
		sample(Shape::EventAlias, event_id(301).as_bytes(), Reason::Identity),
		sample(Shape::PurgeResidue, &77_u64.to_be_bytes(), Reason::Ownership),
		sample(Shape::PurgeResidue, &[], Reason::Ownership),
	];

	assert_eq!(
		cells, expected,
		"the event alias, the stray room id, then the room census left unproven"
	);

	Ok(())
}
