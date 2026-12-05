use std::iter::from_fn;

use tuwunel_core::{Err, utils::BoolExt};

use super::{
	super::{
		key::{Key, Lane, encode, tag},
		runner::{DRAINS, Outcome, PASS, QUEUED, Table},
	},
	UNKNOWN, normal,
};
use crate::test_utils::pdu_id;

#[test]
fn table_starts_a_lane_at_its_head_then_its_floor() {
	let mut table = Table::default();
	let lane = Lane { shortroomid: 1, tag: tag::PROBE };
	let [first, second, third] = [1, 2, 3].map(|count| encode(&pdu_id(count), tag::PROBE));

	table.hint(second.clone());

	assert_eq!(started(&mut table), [(lane, lane.head())], "a lane without a floor");
	assert_eq!(
		table.stepped(lane, Outcome::Handled(second.clone())),
		Some((lane, second.clone())),
		"a drain goes on from the record it ran"
	);

	assert_eq!(
		table.stepped(lane, Outcome::Ended(second.clone())),
		None,
		"and idles at its end"
	);

	table.hint(third);

	assert_eq!(
		started(&mut table),
		[(lane, second.clone())],
		"a drained lane starts at its floor"
	);
	assert_eq!(table.stepped(lane, Outcome::Ended(second)), None);

	table.hint(first.clone());

	assert_eq!(started(&mut table), [(lane, first)], "or at a record hinted behind its floor");
}

#[test]
fn table_sends_a_drain_back_for_a_record_hinted_behind_it() {
	let mut table = Table::default();
	let lane = Lane { shortroomid: 1, tag: tag::PROBE };
	let [first, second, third] = [1, 2, 3].map(|count| encode(&pdu_id(count), tag::PROBE));

	table.hint(second.clone());
	started(&mut table);
	table.hint(first.clone());

	assert_eq!(
		table.stepped(lane, Outcome::Handled(second)),
		Some((lane, first.clone())),
		"a record hinted behind a step in flight sends the drain back"
	);

	table.hint(third.clone());

	assert_eq!(
		table.stepped(lane, Outcome::Ended(first.clone())),
		Some((lane, first)),
		"a record hinted during a step that ended takes another pass"
	);

	assert_eq!(table.stepped(lane, Outcome::Ended(third)), None, "a quiet end idles");
}

#[test]
fn table_bounds_its_drains_and_queue() {
	let mut table = Table::default();
	let lanes = (1..=DRAINS + QUEUED + 1).map(|shortroomid| Lane {
		shortroomid: shortroomid.try_into().expect("a small room id"),
		tag: tag::PROBE,
	});

	lanes.for_each(|lane| table.hint(lane.head()));

	assert_eq!(table.rescan_from(), None, "a full queue holds the rescan back");
	assert_eq!(drain_all(&mut table), QUEUED, "every waiting lane runs");
	assert_eq!(
		table.rescan_from(),
		Some(Lane::default().prefix()),
		"lanes past the queue are left to a rescan from the head"
	);
}

#[test]
fn long_pass_yields_to_a_waiting_lane() {
	let mut table = Table::default();
	let lanes: Vec<_> = (1..=DRAINS + 1)
		.map(|shortroomid| Lane {
			shortroomid: shortroomid.try_into().expect("a small room id"),
			tag: tag::PROBE,
		})
		.collect();

	for lane in &lanes {
		table.hint(lane.head());
	}

	let running = started(&mut table);
	let (long, _) = running[0];
	let waiting = lanes[DRAINS];
	let record = |count| encode(&normal(long.shortroomid, count), tag::PROBE);

	assert_eq!(running.len(), DRAINS, "every drain is taken, one lane waiting");

	let last: u64 = PASS.try_into().expect("a small bound");

	for count in 1..last {
		assert_eq!(
			table.stepped(long, Outcome::Handled(record(count))),
			Some((long, record(count))),
			"a pass goes on short of its bound"
		);
	}

	assert_eq!(table.stepped(long, Outcome::Handled(record(last))), None, "then yields");
	assert_eq!(started(&mut table), [(waiting, waiting.head())], "to the lane that waited");

	let (other, _) = running[1];

	assert_eq!(table.stepped(other, Outcome::Ended(other.head())), None);
	assert_eq!(
		started(&mut table),
		[(long, record(last))],
		"and goes on from where it stopped once a drain is free"
	);

	for count in 1..=last.saturating_add(1) {
		assert_eq!(
			table.stepped(long, Outcome::Handled(record(count))),
			Some((long, record(count))),
			"a pass no lane waits behind is unbounded"
		);
	}
}

#[test]
fn table_rescan_starts_lanes_at_their_heads() {
	let mut table = Table::scanning();
	let lane = Lane { shortroomid: 1, tag: tag::PROBE };
	let unknown = Lane { shortroomid: 1, tag: UNKNOWN };
	let record = encode(&pdu_id(5), tag::PROBE);

	assert_eq!(table.rescan_from(), Some(Lane::default().prefix()), "a new table scans");

	table.rescanned(Ok(Some(unknown)));

	assert_eq!(table.rescan_from(), unknown.successor(), "an unknown lane is passed over");
	assert!(started(&mut table).is_empty(), "and never drained");

	table.hint(record.clone());
	started(&mut table);
	table.stepped(lane, Outcome::Ended(record));
	table.rescanned(Ok(Some(lane)));

	assert_eq!(
		started(&mut table),
		[(lane, lane.head())],
		"a rescanned lane starts at its head"
	);

	table.rescanned(Ok(None));

	assert_eq!(table.rescan_from(), None, "the rescan ends with the map");
}

#[test]
fn failed_reads_wait_for_the_next_tick() {
	let mut table = Table::default();
	let lane = Lane { shortroomid: 1, tag: tag::PROBE };
	let [first, second] = [1, 2].map(|count| encode(&pdu_id(count), tag::PROBE));

	table.hint(first.clone());
	started(&mut table);
	table.hint(second);

	assert_eq!(
		table.stepped(lane, Outcome::Failed(first)),
		None,
		"a failed read ends the pass, whatever was hinted"
	);

	assert_eq!(table.rescan_from(), None, "and rescans nothing yet");
	assert!(table.ticked(), "the tick starts a sweep");
	assert_eq!(
		table.rescan_from(),
		Some(Lane::default().prefix()),
		"and the rescan the read put off"
	);

	assert!(table.ticked().is_false(), "a sweep still running is not started again");

	table.rescanned(Ok(Some(lane)));

	assert_eq!(started(&mut table), [(lane, lane.head())], "the rescan finds the lane");

	table.swept();
	table.rescanned(Err!(Database("the rescan's read failed")));

	assert_eq!(table.rescan_from(), None, "a failed rescan read ends the rescan");
	assert!(table.ticked(), "the next tick sweeps again");
	assert_eq!(table.rescan_from(), Some(Lane::default().prefix()), "and rescans from the head");
}

fn started(table: &mut Table) -> Vec<(Lane, Key)> { table.start().collect() }

/// Ends every pass until no lane waits, returning how many lanes ran.
///
/// # Panics
///
/// When more drains start at once than the table's bound.
fn drain_all(table: &mut Table) -> usize {
	from_fn(|| {
		let running = started(table);

		assert!(running.len() <= DRAINS, "at most a drain's worth runs at once");

		for (lane, from) in &running {
			table.stepped(*lane, Outcome::Ended(from.clone()));
		}

		running
			.is_empty()
			.is_false()
			.then_some(running.len())
	})
	.sum()
}
