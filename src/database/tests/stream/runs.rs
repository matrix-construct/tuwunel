use std::{pin::pin, sync::Arc};

use futures::{FutureExt, Stream, StreamExt};
use tuwunel_core::Result;

use super::{
	COLD_PREFIX, Project, RunRow, answer, cold_state, collected, default_state, refusing,
	run_key, store_run,
};
use crate::{
	KeyBuf, Map, SEP,
	keyval::KeyVal,
	stream::{Moves, Runs, State},
	tests::open_database,
};

/// A run's answer as a case collects it, `None` for an error item.
type Answer = Option<RunRow>;

/// Targets asking each run for its newest row.
const TAIL: [u64; 2] = [u64::MAX; 2];

#[tokio::test]
async fn runs_answer_each_target() -> Result {
	let db = open_database("stream-runs").await?;
	let map = db.get("aliasid_alias")?;

	// Each case stores its fixture under its own prefix, then reads it.
	tail_answers_each_run_newest(map).await;

	// Reads the rows the tail case stored.
	a_stream_outlives_its_prefix(map).await;

	older_targets_find_rows_under_newer_ones(map).await;
	absent_runs_never_hide_the_next(map).await;
	malformed_keys_are_items_the_scan_steps_over(map).await;
	an_eight_byte_key_opens_no_run(map).await;
	a_failed_projection_is_that_runs_item(map).await;
	a_key_extending_the_open_run_is_no_run(map).await;
	two_targets_answer_both(map).await;
	runs_keep_relatives_and_ff_positions_apart(map).await;
	a_reseek_keeps_the_streams_snapshot(map).await;

	// Reads the rows the tail case stored.
	tail_bounds_each_run(map).await;

	an_older_target_takes_two_seeks_at_most(map).await;
	two_targets_take_three_seeks_at_most(map).await;

	Ok(())
}

/// A run scan that reads a cached row and then reaches an uncached one yields
/// the row and the error once, then ends without a reseek.
///
/// Only the first row is warmed, so the cursor's one step lands on an uncached
/// block.
pub(super) async fn a_failed_run_scan_ends_without_a_reseek(map: &Arc<Map>) -> Result {
	map.get(&run_key(COLD_PREFIX, b"a", 2)).await?;

	let (answers, moves) = drained(cursor(cold_state(map), COLD_PREFIX, TAIL)).await;

	assert_eq!(answers, [at(COLD_PREFIX, b"a", 2), None]);
	assert_eq!(moves, Moves { steps: 1, seeks: 0 });

	Ok(())
}

/// A run scan whose first seek misses the block cache seeks on the pool from
/// its prefix, then answers every run.
///
/// The map's first row sits under another prefix ahead of the scan's, so a
/// pooled seek that lost its key would land there and end the scan empty.
pub(super) async fn a_cold_run_scan_reads_through_the_pool(map: &Arc<Map>) {
	let runs = map.raw_stream_prefix_runs(COLD_PREFIX, TAIL, answer);
	let mut runs = pin!(runs);

	assert!(runs.next().now_or_never().is_none(), "the uncached seek did not go to the pool");

	let answers = collected(runs).await;

	assert_eq!(answers, [at(COLD_PREFIX, b"a", 2), at(COLD_PREFIX, b"b", 2)]);
}

/// Each run answers the tail once, with its newest row, whatever its length.
async fn tail_answers_each_run_newest(map: &Arc<Map>) {
	for (run, len) in [(b"a", 1), (b"b", 16), (b"c", 17), (b"d", 48)] {
		store_run(map, b"t\xFF", run, 1..=len);
	}

	assert_eq!(answers(map, b"t\xFF", TAIL).await, tail_answers());
}

/// A scan owns its prefix, so the stream outlives the caller's buffer.
async fn a_stream_outlives_its_prefix(map: &Arc<Map>) {
	let name = String::from("t");
	let stream = runs_of(map, &name);

	drop(name);

	let answers = collected(stream).await;

	assert_eq!(answers, tail_answers());
}

/// An older target finds its row under however many newer rows its run holds,
/// and a run with no row at or below it answers nothing.
async fn older_targets_find_rows_under_newer_ones(map: &Arc<Map>) {
	store_run(map, b"o\xFF", b"a", 81..=100);
	store_run(map, b"o\xFF", b"b", 150..=200);

	assert_eq!(answers(map, b"o\xFF", [90; 2]).await, [at(b"o\xFF", b"a", 90)]);
	assert_eq!(answers(map, b"o\xFF", [160; 2]).await, [
		at(b"o\xFF", b"a", 100),
		at(b"o\xFF", b"b", 160)
	]);
}

/// A run with no row at or below the target, shorter than a reseek or longer,
/// hides no later run, and the scan ends past the prefix.
async fn absent_runs_never_hide_the_next(map: &Arc<Map>) {
	store_run(map, b"e\xFF", b"a", 6..=10);
	store_run(map, b"e\xFF", b"b", 10..=30);
	store_run(map, b"e\xFF", b"c", 3..=4);
	store_run(map, b"e\xFF", b"d", 20..=40);

	assert_eq!(answers(map, b"e\xFF", [5; 2]).await, [at(b"e\xFF", b"c", 4)]);
}

/// A key with no run position is an error item, and the scan steps on past it.
async fn malformed_keys_are_items_the_scan_steps_over(map: &Arc<Map>) {
	let unseparated = [b"m\xFFc\x00".as_slice(), &u64::to_be_bytes(!7)].concat();

	map.insert(b"m\xFFa", b"");
	store_run(map, b"m\xFF", b"b", [5]);
	map.insert(&unseparated, b"");
	store_run(map, b"m\xFF", b"d", [3]);

	assert_eq!(answers(map, b"m\xFF", TAIL).await, [
		None,
		at(b"m\xFF", b"b", 5),
		None,
		at(b"m\xFF", b"d", 3)
	]);
}

/// An eight-byte key is all position and no run, so it opens none.
async fn an_eight_byte_key_opens_no_run(map: &Arc<Map>) {
	map.insert(b"l\xFF\0\0\0\0\0\0", b"");
	store_run(map, b"l\xFF", b"b", [5]);

	let scan = map.raw_stream_prefix_runs(b"l\xFF", TAIL, |(key, _): KeyVal<'_>| Ok(key.len()));
	let lengths = collected(scan).await;

	assert_eq!(lengths, [None, Some(12)]);
}

/// A projection's error is its run's item, and the scan goes on to the next run.
async fn a_failed_projection_is_that_runs_item(map: &Arc<Map>) {
	for run in [b"a", b"b", b"c"] {
		store_run(map, b"n\xFF", run, [1]);
	}

	let scan = map.raw_stream_prefix_runs(b"n\xFF", TAIL, refusing(b"n\xFFb"));
	let answers = collected(scan).await;

	assert_eq!(answers, [at(b"n\xFF", b"a", 1), None, at(b"n\xFF", b"c", 1)]);
}

/// A key extending the open run's key is an error item rather than a run of its
/// own, so the open run's answered target is not answered again.
async fn a_key_extending_the_open_run_is_no_run(map: &Arc<Map>) {
	let nested = [run_key(b"y\xFF", b"a", 5).as_slice(), &[SEP], &u64::to_be_bytes(!9)].concat();

	store_run(map, b"y\xFF", b"a", [3, 5]);
	map.insert(&nested, b"");

	assert_eq!(answers(map, b"y\xFF", TAIL).await, [at(b"y\xFF", b"a", 5), None]);
}

/// Each run yields each distinct row at or below a target once: the older
/// target's row beneath the newer's, one row for both when none lies between
/// them, and nothing for a run with no row at or below either.
async fn two_targets_answer_both(map: &Arc<Map>) {
	let prefix: &[u8] = b"w\xFF";
	let runs = [(b"a", 133..=200), (b"b", 160..=170), (b"c", 120..=140), (b"d", 250..=300)];

	for (run, positions) in runs {
		store_run(map, prefix, run, positions);
	}

	assert_eq!(answers(map, prefix, [180, 150]).await, [
		at(prefix, b"a", 180),
		at(prefix, b"a", 150),
		at(prefix, b"b", 170),
		at(prefix, b"c", 140),
	]);

	assert_eq!(answers(map, prefix, [160; 2]).await, [
		at(prefix, b"a", 160),
		at(prefix, b"b", 160),
		at(prefix, b"c", 140),
	]);
}

/// A run's key beginning another's stays a run of its own, and a position whose
/// stored bytes hold separators still ends its key.
async fn runs_keep_relatives_and_ff_positions_apart(map: &Arc<Map>) {
	// The oldest position stored as `FE ..`, and the newest stored as `FF ..`, a separator.
	const STORED_FE: u64 = 1 << 56;
	const STORED_FF: u64 = STORED_FE - 1;

	let prefix: &[u8] = b"r\xFF";

	store_run(map, prefix, b"aa", [2]);
	store_run(map, prefix, b"a", [1]);
	store_run(map, prefix, b"b", [STORED_FE, STORED_FF, 255, 1]);
	store_run(map, b"q\xFF", b"a", [1]);
	store_run(map, b"s\xFF", b"a", [1]);

	let answered = |b| [at(prefix, b"aa", 2), at(prefix, b"a", 1), at(prefix, b"b", b)];

	assert_eq!(answers(map, prefix, TAIL).await, answered(STORED_FE));
	assert_eq!(answers(map, prefix, [STORED_FF; 2]).await, answered(STORED_FF));
	assert_eq!(answers(map, prefix, [254; 2]).await, answered(1));
}

/// A reseek moves the stream's own iterator, so a row stored after the stream
/// began stays out of it.
///
/// The row is stored after the first item, so a reseek that opened a fresh
/// iterator would find it where the stream's own snapshot does not.
async fn a_reseek_keeps_the_streams_snapshot(map: &Arc<Map>) {
	let prefix: &[u8] = b"x\xFF";

	store_run(map, prefix, b"a", 1..=20);
	store_run(map, prefix, b"b", [10]);

	let runs = map.raw_stream_prefix_runs(prefix, TAIL, answer);
	let mut runs = pin!(runs);
	let first = runs
		.next()
		.map(|item| item.and_then(Result::ok))
		.await;

	// Past `a`'s next 16 rows the scan reseeks, and that reseek lands on `b`.
	map.insert(&run_key(prefix, b"b", 11), b"");

	let rest = collected(runs).await;

	assert_eq!(first, at(prefix, b"a", 20));
	assert_eq!(rest, [at(prefix, b"b", 10)]);
	assert_eq!(answers(map, prefix, TAIL).await, [at(prefix, b"a", 20), at(prefix, b"b", 11)]);
}

/// A tail scan steps over at most [`RESEEK_AFTER`](crate::RESEEK_AFTER) rows of
/// a run and then reseeks, so it never visits a run's later rows.
///
/// The tail case's runs hold 1, 16, 17 and 48 rows: 1 + 16 + 16 + 16 steps, and
/// a reseek past each of the two longer runs.
async fn tail_bounds_each_run(map: &Arc<Map>) {
	let (answers, moves) = drained(cursor(default_state(map), b"t\xFF", TAIL)).await;

	assert_eq!(answers, tail_answers());
	assert_eq!(moves, Moves { steps: 49, seeks: 2 });
}

/// An older target costs at most two seeks: one to its row and one past the
/// run's rest.
///
/// Twenty rows lie above the target and twenty below it, so each stretch takes
/// 16 steps and a reseek.
async fn an_older_target_takes_two_seeks_at_most(map: &Arc<Map>) {
	store_run(map, b"p\xFF", b"a", 160..=200);

	let (answers, moves) = drained(cursor(default_state(map), b"p\xFF", [180; 2])).await;

	assert_eq!(answers, [at(b"p\xFF", b"a", 180)]);
	assert_eq!(moves, Moves { steps: 32, seeks: 2 });
}

/// Two targets cost at most three seeks: one to each target's row and one past
/// the run's rest.
///
/// Each of the three stretches, above the newer target, between the two and
/// below the older, is longer than 16 rows.
async fn two_targets_take_three_seeks_at_most(map: &Arc<Map>) {
	store_run(map, b"v\xFF", b"a", 133..=200);

	let (answers, moves) = drained(cursor(default_state(map), b"v\xFF", [180, 150])).await;

	assert_eq!(answers, [at(b"v\xFF", b"a", 180), at(b"v\xFF", b"a", 150)]);
	assert_eq!(moves, Moves { steps: 48, seeks: 3 });
}

/// Collects a scan's answers, each error item as `None`.
async fn answers(map: &Arc<Map>, prefix: &[u8], targets: [u64; 2]) -> Vec<Answer> {
	collected(map.raw_stream_prefix_runs(prefix, targets, answer)).await
}

/// Builds a scan over a prefix that lives only in this call.
fn runs_of<'a>(
	map: &'a Arc<Map>,
	name: &str,
) -> impl Stream<Item = Result<RunRow>> + Send + use<'a> {
	let prefix = [name.as_bytes(), &[SEP]].concat();

	map.raw_stream_prefix_runs(&prefix, TAIL, answer)
}

/// Builds a run cursor directly over a state, so a case can read its moves.
fn cursor<'a>(state: State<'a>, prefix: &[u8], targets: [u64; 2]) -> Runs<'a, Project> {
	let state = state.init_fwd(Some(prefix));

	Runs::new(state, KeyBuf::from_slice(prefix), targets, answer)
}

/// Drains a run cursor, each error item as `None`, and reports its moves.
async fn drained(mut runs: Runs<'_, Project>) -> (Vec<Answer>, Moves) {
	let answers = collected(runs.by_ref()).await;

	(answers, runs.moves())
}

fn tail_answers() -> [Answer; 4] {
	[
		at(b"t\xFF", b"a", 1),
		at(b"t\xFF", b"b", 16),
		at(b"t\xFF", b"c", 17),
		at(b"t\xFF", b"d", 48),
	]
}

fn at(prefix: &[u8], run: &[u8], position: u64) -> Answer {
	Some(([prefix, run].concat(), position))
}
