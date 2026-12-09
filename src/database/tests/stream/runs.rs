use std::sync::Arc;

use futures::{Stream, StreamExt};
use tuwunel_core::{Result, err};

use super::{RunRow, answer, run_key, store_run};
use crate::{Map, SEP, keyval::KeyVal, tests::open_database};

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

	Ok(())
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

	let answers: Vec<Answer> = stream.map(Result::ok).collect().await;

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

	let lengths: Vec<_> = map
		.raw_stream_prefix_runs(b"l\xFF", TAIL, |(key, _): KeyVal<'_>| Ok(key.len()))
		.map(Result::ok)
		.collect()
		.await;

	assert_eq!(lengths, [None, Some(12)]);
}

/// A projection's error is its run's item, and the scan goes on to the next run.
async fn a_failed_projection_is_that_runs_item(map: &Arc<Map>) {
	for run in [b"a", b"b", b"c"] {
		store_run(map, b"n\xFF", run, [1]);
	}

	let refuse_b = |row: KeyVal<'_>| {
		answer(row).and_then(|found| {
			Some(found)
				.filter(|(run, _)| run != b"n\xFFb")
				.ok_or_else(|| err!(Database("The projection refused the run.")))
		})
	};

	let answers: Vec<Answer> = map
		.raw_stream_prefix_runs(b"n\xFF", TAIL, refuse_b)
		.map(Result::ok)
		.collect()
		.await;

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

/// Collects a scan's answers, each error item as `None`.
async fn answers(map: &Arc<Map>, prefix: &[u8], targets: [u64; 2]) -> Vec<Answer> {
	map.raw_stream_prefix_runs(prefix, targets, answer)
		.map(Result::ok)
		.collect()
		.await
}

/// Builds a scan over a prefix that lives only in this call.
fn runs_of<'a>(
	map: &'a Arc<Map>,
	name: &str,
) -> impl Stream<Item = Result<RunRow>> + Send + use<'a> {
	let prefix = [name.as_bytes(), &[SEP]].concat();

	map.raw_stream_prefix_runs(&prefix, TAIL, answer)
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
