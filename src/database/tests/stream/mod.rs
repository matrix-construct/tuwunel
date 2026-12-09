mod runs;
mod seeks;

use std::sync::Arc;

use futures::{Stream, StreamExt, stream::FusedStream};
use tuwunel_core::{Result, arrayvec::ArrayVec, err};

use self::{
	runs::{a_cold_run_scan_reads_through_the_pool, a_failed_run_scan_ends_without_a_reseek},
	seeks::{a_failed_seek_ends_the_key_stream, cold_seeks_read_through_the_pool},
};
use super::{database_path, open_at};
use crate::{
	Database, Map, SEP,
	keyval::KeyVal,
	map::{cache_iter_options_default, iter_options_default},
	stream::{Items, KeysRev, State},
};

/// Whether each item a case read was `Ok` rather than an error.
type ItemOutcomes = ArrayVec<bool, MAX_ITEMS>;

/// A run's row as the test projection returns it: its key before the
/// separator, and its position.
type RunRow = (Vec<u8>, u64);

/// The test projection, as a cursor built directly holds it.
type Project = fn(KeyVal<'_>) -> Result<RunRow>;

const COLD_PREFIX: &[u8] = b"c\xFF";

/// The rows each cold map stores, as prefix, run and position: one row ahead of
/// [`COLD_PREFIX`], then two runs of two rows under it.
const COLD_ROWS: [(&[u8], &[u8], u64); 5] = [
	(b"b\xFF", b"a", 1),
	(COLD_PREFIX, b"a", 2),
	(COLD_PREFIX, b"a", 1),
	(COLD_PREFIX, b"b", 2),
	(COLD_PREFIX, b"b", 1),
];

/// Each value exceeds the largest catalog block size, so each row occupies its
/// own data block.
///
/// Reading one row then warms its block alone, so the mid-scan case finds the
/// next row cold.
static COLD_VALUE: [u8; 5 * 1024] = [0; 5 * 1024];

/// A case reads at most this many items from a cursor it drains, so a stream
/// that never ends fails the case instead of hanging it.
const MAX_ITEMS: usize = 8;

/// Each cold case reads its own map, so no case's reads warm another's rows.
const COLD_MAPS: [&str; 7] = [
	"userid_avatarurl",
	"userid_blurhash",
	"userid_displayname",
	"userid_devicelistversion",
	"userid_dehydrateddevice",
	"userid_erased",
	"userid_delayid",
];

#[tokio::test]
async fn cold_cursors_fail_once_or_read_through_the_pool() -> Result {
	let path = database_path("stream-cold");
	let db = open_at(&path, &["fresh"]).await?;
	let stored = store_cold(&db, &COLD_MAPS);

	drop(db);

	// Reopened even after a failure, so the database is removed when it closes.
	let db = open_at(&path, &["cleanup"]).await?;
	let [forward, reverse, scanned, failed_runs, pooled_runs, failed_seeks, pooled_seeks] =
		COLD_MAPS;

	stored?;
	a_failed_first_seek_is_yielded_once(db.get(forward)?, db.get(reverse)?).await;
	a_failure_mid_scan_is_yielded_once(db.get(scanned)?).await?;
	a_failed_run_scan_ends_without_a_reseek(db.get(failed_runs)?).await?;
	a_cold_run_scan_reads_through_the_pool(db.get(pooled_runs)?).await;
	a_failed_seek_ends_the_key_stream(db.get(failed_seeks)?).await;
	cold_seeks_read_through_the_pool(db.get(pooled_seeks)?).await;

	Ok(())
}

/// Stores [`COLD_ROWS`] into each named map's table files.
///
/// Reopening clears any blocks the flush warmed, so each case starts with cold
/// rows.
fn store_cold(db: &Database, maps: &[&str]) -> Result {
	maps.iter().try_for_each(|name| {
		let map = db.get(name)?;

		for (prefix, run, position) in COLD_ROWS {
			map.insert(&run_key(prefix, run, position), &COLD_VALUE);
		}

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
	let [(prefix, run, position), ..] = COLD_ROWS;

	map.get(&run_key(prefix, run, position)).await?;

	let items = Items::from(cold_state(map).init_fwd(None));

	assert_ends_after(items, &[true, false], "cursor past a cached row").await;

	Ok(())
}

/// Builds a cursor that reads the block cache alone, so an uncached block fails
/// it.
fn cold_state(map: &Arc<Map>) -> State<'_> {
	State::new(map, cache_iter_options_default(map.engine()))
}

/// Builds a cursor that reads through to storage, as a map stream's does.
fn default_state(map: &Arc<Map>) -> State<'_> {
	State::new(map, iter_options_default(map.engine()))
}

/// Asserts that a cursor stream yields items whose kinds match `expected`, a
/// row or an error, and then reports its end.
async fn assert_ends_after<S, T>(mut stream: S, expected: &[bool], case: &str)
where
	S: FusedStream<Item = Result<T>> + Unpin,
{
	let actual = outcomes(stream.by_ref()).await;

	assert_eq!(actual.as_slice(), expected, "{case}");
	assert!(stream.is_terminated(), "{case}: the stream did not report its end");
}

/// Collects at most [`MAX_ITEMS`] items, each error item as `None`.
///
/// An error keeps its place in the sequence, so a case compares it with an
/// expected `None`.
async fn collected<S, T>(stream: S) -> Vec<Option<T>>
where
	S: Stream<Item = Result<T>>,
{
	stream
		.take(MAX_ITEMS)
		.map(Result::ok)
		.collect()
		.await
}

/// Reads at most [`MAX_ITEMS`] items, each as whether it was `Ok`.
async fn outcomes<S, T>(stream: S) -> ItemOutcomes
where
	S: Stream<Item = Result<T>>,
{
	stream
		.take(MAX_ITEMS)
		.map(|item| item.is_ok())
		.collect()
		.await
}

/// Projects like [`answer`], but fails the row of the run whose key before its
/// separator is `refused`.
fn refusing(refused: &[u8]) -> impl Fn(KeyVal<'_>) -> Result<RunRow> + Send {
	move |row| {
		let found = answer(row)?;

		Some(found)
			.filter(|(run, _)| run != refused)
			.ok_or_else(|| err!(Database("The projection refused the run.")))
	}
}

/// Projects a run's row to its key before the separator and its position.
///
/// The position is the stored suffix decoded: big-endian, then complemented.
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
