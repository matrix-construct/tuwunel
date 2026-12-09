use std::{convert::identity, pin::pin, slice, sync::Arc};

use futures::{FutureExt, StreamExt};
use tuwunel_core::Result;

use super::{
	COLD_PREFIX, Project, RunRow, answer, cold_state, collected, default_state, outcomes,
	refusing, run_key, store_run,
};
use crate::{
	KeyBuf, Map,
	stream::{Moves, Seeks, State},
	tests::open_database,
};

/// A key's answer as a case collects it, `None` for an error item.
///
/// `Some(None)` is a key answered without a row: its run holds none at or below
/// the key's position.
type Answer = Option<Option<RunRow>>;

/// A key's answer when its run holds no row at or below its position.
const ABSENT: Answer = Some(None);

/// A key's error item.
const FAILED: Answer = None;

type Cursor<'a> = Seeks<'a, slice::Iter<'a, Vec<u8>>, Project>;

#[tokio::test]
async fn seeks_answer_one_item_per_key() -> Result {
	let db = open_database("stream-seeks").await?;
	let map = db.get("aliasid_alias")?;

	// Distinct prefixes keep the cases apart on the shared map.
	a_stepped_over_run_is_not_an_answer(map).await;
	keys_past_the_last_row_are_each_none(map).await;
	a_run_with_only_newer_rows_answers_none(map).await;
	one_run_at_two_anchors(map).await;
	a_failed_projection_is_that_keys_item(map).await;
	a_long_gap_costs_one_seek(map).await;
	a_damaged_row_in_a_keys_run_is_an_error(map).await;
	the_stream_ends_with_its_keys(map).await;

	Ok(())
}

/// A merge read whose initial seek fails yields that error once and then ends,
/// leaving its later keys unanswered.
pub(super) async fn a_failed_seek_ends_the_key_stream(map: &Arc<Map>) {
	let keys = [(b"a", 2), (b"a", 1), (b"b", 2)]
		.map(|(run, position)| run_key(COLD_PREFIX, run, position));

	let items = outcomes(cursor(cold_state(map), &keys)).await;

	assert_eq!(items.as_slice(), [false]);
}

/// A merge read whose initial seek misses the block cache seeks on the pool,
/// then answers every key.
///
/// The second key's position lies above its run's newest row, so that row
/// answers it.
pub(super) async fn cold_seeks_read_through_the_pool(map: &Arc<Map>) {
	let keys = [run_key(COLD_PREFIX, b"a", 1), run_key(COLD_PREFIX, b"b", 3)];
	let seeks = map.raw_stream_seeks(keys.into_iter(), answer);
	let mut seeks = pin!(seeks);

	assert!(
		seeks.next().now_or_never().is_none(),
		"the uncached seek did not go to the pool"
	);

	let answers = collected(seeks).await;

	assert_eq!(answers, [at(COLD_PREFIX, b"a", 1), at(COLD_PREFIX, b"b", 2)]);
}

/// A run the cursor steps over on its way to a key answers nothing.
async fn a_stepped_over_run_is_not_an_answer(map: &Arc<Map>) {
	let prefix: &[u8] = b"k\xFF";

	for run in [b"A", b"B", b"C"] {
		store_run(map, prefix, run, [5]);
	}

	let keys = [run_key(prefix, b"A", 9), run_key(prefix, b"C", 9)];

	assert_eq!(answers(map, keys).await, [at(prefix, b"A", 5), at(prefix, b"C", 5)]);
}

/// Each key past the map's last row answers `None`, and the stream still
/// yields an item for every key.
async fn keys_past_the_last_row_are_each_none(map: &Arc<Map>) {
	let keys = [b"x", b"y", b"z"].map(|run| run_key(b"\xFF", run, 1));

	assert_eq!(answers(map, keys).await, [ABSENT; 3]);
}

/// A key whose run holds only newer rows lands on the next run's row, which
/// answers that key `None` and the next key its own.
async fn a_run_with_only_newer_rows_answers_none(map: &Arc<Map>) {
	let prefix: &[u8] = b"j\xFF";

	store_run(map, prefix, b"X", 10..=20);
	store_run(map, prefix, b"Y", [3]);

	let keys = [run_key(prefix, b"X", 5), run_key(prefix, b"Y", 5)];

	assert_eq!(answers(map, keys).await, [ABSENT, at(prefix, b"Y", 3)]);
}

/// Keys at two positions of one run each find their row, and the cursor stays
/// on a row that answered, so a later key it also answers finds it again.
///
/// The run holds rows at 30, 20 and 10, so keys at 25 and 22 share the row at
/// 20.
async fn one_run_at_two_anchors(map: &Arc<Map>) {
	let prefix: &[u8] = b"i\xFF";

	store_run(map, prefix, b"R", [10, 20, 30]);

	let apart = [run_key(prefix, b"R", 25), run_key(prefix, b"R", 15)];
	let together = [run_key(prefix, b"R", 25), run_key(prefix, b"R", 22)];

	assert_eq!(answers(map, apart).await, [at(prefix, b"R", 20), at(prefix, b"R", 10)]);
	assert_eq!(answers(map, together).await, [at(prefix, b"R", 20), at(prefix, b"R", 20)]);
}

/// A projection's error is its key's item, and the keys after it are answered.
async fn a_failed_projection_is_that_keys_item(map: &Arc<Map>) {
	let prefix: &[u8] = b"h\xFF";
	let runs = [b"a", b"b", b"c"];

	for run in runs {
		store_run(map, prefix, run, [1]);
	}

	let keys = runs.map(|run| run_key(prefix, run, 1));
	let scan = map.raw_stream_seeks(keys.into_iter(), refusing(b"h\xFFb"));
	let answers = collected(scan).await;

	assert_eq!(answers, [at(prefix, b"a", 1), FAILED, at(prefix, b"c", 1)]);
}

/// A key further than [`RESEEK_AFTER`](crate::RESEEK_AFTER) rows ahead costs
/// that many steps and one seek.
///
/// The second key's row lies 40 rows past the first's.
async fn a_long_gap_costs_one_seek(map: &Arc<Map>) {
	let prefix: &[u8] = b"g\xFF";

	store_run(map, prefix, b"G", 51..=100);

	let keys = [run_key(prefix, b"G", 100), run_key(prefix, b"G", 60)];
	let (answers, moves) = drained(cursor(default_state(map), &keys)).await;

	assert_eq!(answers, [at(prefix, b"G", 100), at(prefix, b"G", 60)]);
	assert_eq!(moves, Moves { steps: 16, seeks: 1 });
}

/// A row that shares a key's run bytes at another length is that key's error
/// item, and the next key steps past it.
///
/// The damaged row sorts between the first key and the run's row.
async fn a_damaged_row_in_a_keys_run_is_an_error(map: &Arc<Map>) {
	let prefix: &[u8] = b"e\xFF";
	let damaged = [run_key(prefix, b"R", 9).as_slice(), &[0]].concat();

	store_run(map, prefix, b"R", [5]);
	map.insert(&damaged, b"");

	let keys = [run_key(prefix, b"R", 10), run_key(prefix, b"R", 5)];

	assert_eq!(answers(map, keys).await, [FAILED, at(prefix, b"R", 5)]);
}

/// The stream ends with its keys, even over a key iterator that would go on
/// after its end.
///
/// Collection stops at the first `None`, so only the poll after it can show a
/// resumed key.
async fn the_stream_ends_with_its_keys(map: &Arc<Map>) {
	let prefix: &[u8] = b"f\xFF";
	let key = run_key(prefix, b"a", 1);

	store_run(map, prefix, b"a", [1]);

	let resumed = [None, Some(key.clone())]
		.into_iter()
		.map_while(identity);

	let state = default_state(map).init_fwd(Some(&key));
	let seeks = &mut Seeks::new(state, KeyBuf::from_slice(&key), resumed, answer);
	let answers = collected(seeks.by_ref()).await;
	let after = seeks.next().await;

	assert_eq!(answers, [at(prefix, b"a", 1)]);
	assert!(after.is_none(), "the stream answered a key after its keys ended");
}

/// Collects a merge read's answers, each error item as `None`.
async fn answers<const N: usize>(map: &Arc<Map>, keys: [Vec<u8>; N]) -> Vec<Answer> {
	collected(map.raw_stream_seeks(keys.into_iter(), answer)).await
}

/// Builds a merge cursor directly over a state positioned at the first key, so
/// a case can read its moves.
fn cursor<'a>(state: State<'a>, keys: &'a [Vec<u8>]) -> Cursor<'a> {
	let (first, rest) = keys
		.split_first()
		.expect("a case reads at least one key");

	let state = state.init_fwd(Some(first));

	Seeks::new(state, KeyBuf::from_slice(first), rest.iter(), answer)
}

/// Drains a merge cursor, each error item as `None`, and reports its moves.
async fn drained(mut seeks: Cursor<'_>) -> (Vec<Answer>, Moves) {
	let answers = collected(seeks.by_ref()).await;

	(answers, seeks.moves())
}

fn at(prefix: &[u8], run: &[u8], position: u64) -> Answer {
	Some(Some(([prefix, run].concat(), position)))
}
