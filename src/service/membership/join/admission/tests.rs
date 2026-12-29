use std::collections::{HashMap, HashSet};

use futures::{
	FutureExt,
	stream::{Iter, iter},
};
use ruma::{EventId, OwnedEventId, RoomVersionId, room_id, signatures::Verified};
use serde_json::{from_value, json};
use tuwunel_core::Result;
use tuwunel_matrix::{pdu::Pdu, room_version::rules as room_version_rules};

use super::{Admission, Candidate, Received};

/// How many events a join may ask for in all.
///
/// It is written out here so that a changed limit fails a test.
const LIMIT: usize = 8192;

type Listed = Iter<std::vec::IntoIter<Received>>;

/// Only an event the response did not list is asked for, and only once.
///
/// Three listed events wait. The first cites an event the response listed and
/// this server refused, and the second cites the first. Only the third cites an
/// event the response never listed.
#[test]
fn only_an_unlisted_event_is_asked_for_and_only_once() -> Result {
	let refused = EventId::parse("$refused")?;
	let unlisted = EventId::parse("$unlisted")?;
	let (citing_refused, first) = candidate("$first", &refused)?;
	let (_, second) = candidate("$second", &citing_refused)?;
	let (_, third) = candidate("$third", &unlisted)?;
	let mut admission = admission([Err(refused), Ok(first), Ok(second), Ok(third)]);

	park_all(&mut admission);

	assert_eq!(admission.waiting.len(), 3, "each waits for another event");
	assert_eq!(admission.ask(), [unlisted], "the one the response never listed");
	assert!(admission.ask().is_empty(), "it is not asked for again");

	Ok(())
}

/// A join asks for no more events than its limit, however many rounds it takes.
///
/// The second round counts what the first asked for, so the third gets none
/// though an event is still missing.
#[test]
fn a_join_asks_for_no_more_events_than_its_limit() -> Result {
	let mut admission = admission([]);

	await_unlisted(&mut admission, 0..3)?;

	assert_eq!(admission.ask().len(), 3, "all that are missing so far");

	await_unlisted(&mut admission, 3..=LIMIT)?;

	assert!(!admission.ask().is_empty(), "some are left to ask for");
	assert_eq!(admission.asked.len(), LIMIT, "both rounds together");
	assert!(admission.ask().is_empty(), "the limit is reached");
	assert_eq!(admission.unlisted().count(), 1, "one is left unasked");

	Ok(())
}

/// Leaves an admission waiting for one unlisted event per index.
///
/// The limit counts the events asked for, so none here needs a candidate that
/// waits for it.
fn await_unlisted<Indices>(admission: &mut Admission<Listed>, indices: Indices) -> Result
where
	Indices: IntoIterator<Item = usize>,
{
	let unlisted = indices
		.into_iter()
		.map(|i| Ok((EventId::parse(format!("$unlisted{i}"))?, Vec::new())))
		.collect::<Result<Vec<_>>>()?;

	admission.waiting.extend(unlisted);

	Ok(())
}

fn candidate(event_id: &str, cited: &EventId) -> Result<(OwnedEventId, Candidate)> {
	let event_id = EventId::parse(event_id)?;
	let room_id = room_id!("!room:localhost");
	let value = json!({
		"type": "m.room.topic",
		"state_key": "",
		"content": {},
		"room_id": room_id,
		"sender": "@bob:localhost",
		"origin_server_ts": 1,
		"depth": 2,
		"prev_events": [cited],
		"auth_events": [cited],
		"hashes": { "sha256": "" },
	});

	let rules = room_version_rules(&RoomVersionId::V11)?;
	let (pdu, value) =
		Pdu::from_object_federation(room_id, &event_id, from_value(value)?, &rules)?;

	Ok((event_id.clone(), ((event_id, pdu, value, Verified::All), true)))
}

fn admission<Events>(events: Events) -> Admission<Listed>
where
	Events: IntoIterator<Item = Received>,
{
	let events: Vec<_> = events.into_iter().collect();

	Admission {
		incoming: iter(events),
		waiting: HashMap::new(),
		woken: Vec::new(),
		accepted: HashSet::new(),
		listed: HashSet::new(),
		asked: HashSet::new(),
		fetches: None,
		cork: None,
	}
}

fn park_all(admission: &mut Admission<Listed>) {
	while let Some(candidate) = admission.next().now_or_never().flatten() {
		let admissible = admission.admissible(candidate, None);

		assert!(admissible.is_none(), "every event cites one not admitted");
	}
}
