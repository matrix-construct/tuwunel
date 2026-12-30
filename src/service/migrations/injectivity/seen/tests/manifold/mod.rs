//! Tests the repair's reads of the event family alone.
//!
//! Once a database's state has migrated, no state names a short state key, so a
//! repair that still judged that family would report rows nothing uses.

use tuwunel_core::{Result, config::Figment};

use super::{EVENTS, STATEKEYS, seed_aliases};
use crate::{
	integrity::short_ids::identity::{
		Family, Kind, census, census_events, consistent, events_consistent,
	},
	test_utils::fixture,
};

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

fn config() -> Figment { Figment::new().merge(("admin.room.create", false)) }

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

fn event_id(short: u64) -> String { format!("$cell{short}:example.org") }

fn statekey(short: u64) -> Vec<u8> {
	[b"m.room.member\xff".as_slice(), format!("@{short}:example.org").as_bytes()].concat()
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
