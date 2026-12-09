mod runs;

use std::sync::Arc;

use futures::{StreamExt, stream::FusedStream};
use tuwunel_core::{Result, arrayvec::ArrayVec, err};

use super::{database_path, open_at};
use crate::{
	Database, Map, SEP,
	keyval::KeyVal,
	map::cache_iter_options_default,
	stream::{Items, KeysRev, State},
};

/// Whether each item a cold case read was a row rather than an error.
type ItemOutcomes = ArrayVec<bool, MAX_ITEMS>;

/// A run's row as the test projection returns it: its key before the
/// separator, and its position.
type RunRow = (Vec<u8>, u64);

const COLD_ROWS: u8 = 3;

/// Each value exceeds the largest catalog block size, so each row occupies its
/// own data block.
///
/// Reading one row then warms its block alone, so the mid-scan case finds the
/// next row cold.
static COLD_VALUE: [u8; 5 * 1024] = [0; 5 * 1024];

/// A cold case reads at most this many items, so a stream that never ends fails
/// the case instead of hanging it.
const MAX_ITEMS: usize = 4;

/// Each cold case reads its own map, so no case's reads warm another's rows.
const COLD_MAPS: [&str; 3] = ["userid_avatarurl", "userid_blurhash", "userid_displayname"];

#[tokio::test]
async fn cold_cursors_end_after_their_error() -> Result {
	let path = database_path("stream-cold");
	let db = open_at(&path, &["fresh"]).await?;
	let stored = store_cold(&db, &COLD_MAPS);

	drop(db);

	// Reopened even after a failure, so the database is removed when it closes.
	let db = open_at(&path, &["cleanup"]).await?;
	let [forward, reverse, scanned] = COLD_MAPS;

	stored?;
	a_failed_first_seek_is_yielded_once(db.get(forward)?, db.get(reverse)?).await;
	a_failure_mid_scan_is_yielded_once(db.get(scanned)?).await
}

/// Stores [`COLD_ROWS`] rows into each named map's table files.
///
/// Reopening clears any blocks the flush warmed, so each case starts with cold
/// rows.
fn store_cold(db: &Database, maps: &[&str]) -> Result {
	maps.iter().try_for_each(|name| {
		let map = db.get(name)?;

		(0..COLD_ROWS).for_each(|row| map.insert(&cold_key(row), &COLD_VALUE));
		map.sort()
	})
}

/// A cursor whose first seek finds no cached block yields that error once and
/// then ends, in either direction.
async fn a_failed_first_seek_is_yielded_once(forward: &Arc<Map>, reverse: &Arc<Map>) {
	let items = Items::from(cold_state(forward).init_fwd(None));
	let keys = KeysRev::from(cold_state(reverse).init_rev(None));

	assert_ends_after(items, &[false], "forward cursor").await;
	assert_ends_after(keys, &[false], "reverse cursor").await;
}

/// A cursor that reads a cached row and then reaches an uncached one yields the
/// row, the error once, and then ends.
async fn a_failure_mid_scan_is_yielded_once(map: &Arc<Map>) -> Result {
	map.get(&cold_key(0)).await?;

	let items = Items::from(cold_state(map).init_fwd(None));

	assert_ends_after(items, &[true, false], "cursor past a cached row").await;

	Ok(())
}

/// Builds a cursor that reads the block cache alone, so an uncached block fails
/// it.
fn cold_state(map: &Arc<Map>) -> State<'_> {
	State::new(map, cache_iter_options_default(map.engine()))
}

/// Asserts that a cursor stream yields items whose kinds match `expected`, a
/// row or an error, and then reports its end.
async fn assert_ends_after<S, T>(mut stream: S, expected: &[bool], case: &str)
where
	S: FusedStream<Item = Result<T>> + Unpin,
{
	let actual: ItemOutcomes = stream
		.by_ref()
		.take(MAX_ITEMS)
		.map(|item| item.is_ok())
		.collect()
		.await;

	assert_eq!(actual.as_slice(), expected, "{case}");
	assert!(stream.is_terminated(), "{case}: the stream did not report its end");
}

fn cold_key(row: u8) -> [u8; 2] { [b'c', row] }

/// Projects a run's row to its key before the separator and its position.
fn answer((key, _): KeyVal<'_>) -> Result<RunRow> {
	key.split_last_chunk()
		.and_then(|(run, position)| Some((run.split_last()?.1, *position)))
		.map(|(run, position)| (run.to_vec(), !u64::from_be_bytes(position)))
		.ok_or_else(|| err!(Database("A key holds no run position.")))
}

/// Stores a run's rows, one at each position.
fn store_run<Positions>(map: &Map, prefix: &[u8], run: &[u8], positions: Positions)
where
	Positions: IntoIterator<Item = u64>,
{
	positions
		.into_iter()
		.for_each(|position| map.insert(&run_key(prefix, run, position), b""));
}

/// Builds a run's key: the prefix, the run and its separator, then the position
/// in stored form.
fn run_key(prefix: &[u8], run: &[u8], position: u64) -> Vec<u8> {
	[prefix, run, &[SEP], &u64::to_be_bytes(!position)].concat()
}
