//! Reports the workloads' percentiles, count permit holds and the store's
//! write counters.
//!
//! Every permit the server dispatches while a workload runs is timed, its own
//! and those of other writes alike. A workload tells its events' holds apart
//! by their counts, which are the events' sequence numbers.

use std::{
	collections::{BTreeMap, BTreeSet},
	ffi::CStr,
	fmt::Arguments,
	fs::read_to_string,
	sync::{Arc, Mutex},
	time::{Duration, Instant},
};

use tuwunel_core::{
	Err, Result, err,
	itertools::{
		Either::{Left, Right},
		Itertools,
	},
	result::NotFound,
	utils::two_phase_counter::HoldObserver,
};
use tuwunel_database::Map;
use tuwunel_service::Services;

use crate::observe::Backlog;

/// Each latency field reports these nearest-rank percentiles, per mille, under
/// their labels.
const PERCENTILES: [(usize, &str); 4] = [(500, "50"), (950, "95"), (990, "99"), (999, "999")];

/// The map of effect records an event's write leaves for the obligation
/// runner.
const RECORDS: &str = "roomeffectpdu_obligation";

/// The map of records the runner parked.
const PARKED: &str = "roomeffectpdu_parked";

/// A map's entries in its active memtable and in its immutable ones.
const MEMTABLE_ENTRIES: MemtableProperties =
	[c"rocksdb.num-entries-active-mem-table", c"rocksdb.num-entries-imm-mem-tables"];

/// A map's deletes in its active memtable and in its immutable ones.
const MEMTABLE_DELETES: MemtableProperties =
	[c"rocksdb.num-deletes-active-mem-table", c"rocksdb.num-deletes-imm-mem-tables"];

/// A timed permit records its sequence number, how long it was held, and when
/// it retired.
#[derive(Clone, Copy)]
pub(crate) struct Hold {
	pub(crate) id: u64,
	pub(crate) held: Duration,
	pub(crate) retired: Instant,
}

/// Every timed permit's hold accumulates here, in retirement order.
pub(crate) type Holds = Arc<Mutex<Vec<Hold>>>;

/// A workload's own permits' holds, keyed by their sequence numbers.
///
/// A count with no entry had no hold recorded.
pub(crate) type OwnHolds = BTreeMap<u64, Duration>;

/// A span's fold carries the earliest dispatch and the latest retirement.
type Span = (Option<Instant>, Option<Instant>);

/// Compaction's bytes written and read, in gigabytes.
type Compaction = (f64, f64);

/// A memtable count sums one integer property over the active memtable and the
/// immutable ones.
type MemtableProperties = [&'static CStr; 2];

/// The map of outstanding obligation records, where the server keeps one.
type ObligationRecords<'a> = Option<&'a Arc<Map>>;

/// A forced replay's member permits: the longest held, and the staging's span.
pub(crate) struct Staging {
	/// The longest hold, in microseconds.
	pub(crate) longest_us: u128,

	/// From the first member's dispatch to the last retirement among the others
	/// than the longest held, in microseconds.
	pub(crate) staged_us: u128,
}

/// A map's deletes still held as tombstones, in its memtables and in its tables.
///
/// The two counts come from separate property reads, so a flush between them
/// can move deletes from the one to the other.
pub(crate) struct Tombstones {
	memtable: u64,
	tables: u64,
}

/// Holds the store's cumulative write counters at one instant.
pub(crate) struct Counts {
	/// Keys written, from the engine's sequence number.
	keys: u64,

	/// Write operations, as the database statistics print them.
	writes: u64,

	/// Write groups committed together.
	groups: u64,

	/// Bytes the writes carried, in hundredths of a gigabyte as printed.
	ingest_gb: f64,

	/// Bytes written to the log, as printed.
	wal_gb: f64,

	/// Bytes compaction wrote, summed over the columns, as printed.
	compaction_written_gb: f64,

	/// Bytes compaction read, likewise.
	compaction_read_gb: f64,
}

/// Times every permit dispatched from now on.
///
/// Holds before this call were set up by the fixture, so a workload calls it
/// as its clock starts.
pub(crate) fn observe_holds(services: &Services) -> Holds {
	let holds = Holds::default();

	services
		.globals
		.observe_count_holds(record_holds(holds.clone()));

	holds
}

fn record_holds(holds: Holds) -> HoldObserver {
	// type-erasure boundary
	Box::new(move |id, held| {
		let hold = Hold { id, held, retired: Instant::now() };

		holds.lock().expect("locked").push(hold);
	})
}

/// Splits the recorded holds' durations into those of `ids` and all the
/// others.
///
/// The first holds the durations of the permits numbered in `ids`; the second,
/// every other recorded duration.
pub(crate) fn split_holds(holds: &Holds, ids: &BTreeSet<u64>) -> (Vec<Duration>, Vec<Duration>) {
	partition_holds(holds, ids, |hold| hold.held)
}

/// Splits the recorded holds as `split_holds` does, keying those of `ids` by
/// their counts.
///
/// A workload that pairs each of its events with its own hold looks it up
/// there.
pub(crate) fn split_holds_by_id(holds: &Holds, ids: &BTreeSet<u64>) -> (OwnHolds, Vec<Duration>) {
	partition_holds(holds, ids, |hold| (hold.id, hold.held))
}

/// Returns the holds of the permits numbered in `ids`, keyed by their counts.
///
/// Every other hold is left out, unlike `split_holds_by_id`.
pub(crate) fn holds_by_id(holds: &Holds, ids: &BTreeSet<u64>) -> OwnHolds {
	holds
		.lock()
		.expect("locked")
		.iter()
		.filter(|hold| ids.contains(&hold.id))
		.map(|hold| (hold.id, hold.held))
		.collect()
}

fn partition_holds<Own, Sample>(
	holds: &Holds,
	ids: &BTreeSet<u64>,
	sample: impl Fn(&Hold) -> Sample,
) -> (Own, Vec<Duration>)
where
	Own: Default + Extend<Sample>,
{
	holds
		.lock()
		.expect("locked")
		.iter()
		.partition_map(|hold| {
			if ids.contains(&hold.id) {
				Left(sample(hold))
			} else {
				Right(hold.held)
			}
		})
}

/// Formats the sample count and the nearest-rank percentiles of one latency,
/// in microseconds.
///
/// A latency with no samples reports zeros.
pub(crate) fn latency_fields<Samples>(name: &str, samples: Samples) -> String
where
	Samples: IntoIterator<Item = Duration>,
{
	let sorted = samples.into_iter().sorted_unstable();

	sorted_fields(name, sorted.as_slice(), format_args!(""))
}

/// Formats one latency's fields as `latency_fields` does, then its largest
/// sample, in microseconds.
///
/// A latency with no samples reports zeros.
pub(crate) fn latency_max_fields<Samples>(name: &str, samples: Samples) -> String
where
	Samples: IntoIterator<Item = Duration>,
{
	let sorted = samples.into_iter().sorted_unstable();
	let samples = sorted.as_slice();
	let max = samples.last().map_or(0, Duration::as_micros);

	sorted_fields(name, samples, format_args!(" {name}_max_us={max}"))
}

fn sorted_fields(name: &str, sorted: &[Duration], suffix: Arguments<'_>) -> String {
	let percentiles = PERCENTILES
		.iter()
		.format_with(" ", |&(per_mille, label), field| {
			let micros = micros(sorted, per_mille);

			field(&format_args!("{name}_p{label}_us={micros}"))
		});

	format!("{name}_n={} {percentiles}{suffix}", sorted.len())
}

/// Returns the nearest-rank percentile of sorted durations, in microseconds.
fn micros(sorted: &[Duration], per_mille: usize) -> u128 {
	let rank = sorted
		.len()
		.saturating_mul(per_mille)
		.div_ceil(1000)
		.saturating_sub(1);

	sorted.get(rank).map_or(0, Duration::as_micros)
}

/// Returns the time from `from` to `to`.
///
/// It is zero where `to` is the earlier.
pub(crate) fn between(from: Instant, to: Instant) -> Duration {
	to.saturating_duration_since(from)
}

/// Returns the time from `started` to the last append's return; no append gives
/// zero.
pub(crate) fn window(started: Instant, last_return: Option<Instant>) -> Duration {
	last_return.map_or(Duration::ZERO, |last| last.saturating_duration_since(started))
}

/// Formats the event count, the window and the events per second over it.
pub(crate) fn throughput_fields(events: usize, window: Duration) -> String {
	let seconds = window.as_secs_f64();
	let per_second = float(u64::try_from(events).unwrap_or(u64::MAX)) / seconds;

	format!("events={events} seconds={seconds:.3} per_second={per_second:.1}")
}

/// Reads the store's write counters now.
///
/// Writes, commit groups, ingest and log bytes come from the database-wide
/// statistics; compaction is summed over the columns' own statistics.
pub(crate) fn read_counts(services: &Services) -> Result<Counts> {
	let db = services
		.db
		.engine
		.db_property("rocksdb.dbstats")?;

	let writes = line(&db, "Cumulative writes:")?;
	let wal = line(&db, "Cumulative WAL:")?;
	let (compaction_written_gb, compaction_read_gb) = services
		.db
		.iter()
		.map(|(_, map)| compaction(&map.property("rocksdb.cfstats-no-file-histogram")?))
		.try_fold((0.0, 0.0), |(written, read): Compaction, column| {
			column.map(|(column_written, column_read)| {
				(written + column_written, read + column_read)
			})
		})?;

	Ok(Counts {
		keys: services.db.engine.current_sequence(),
		writes: count(writes, "writes")?,
		groups: count(writes, "commit groups")?,
		ingest_gb: gigabytes(writes, "ingest:")?,
		wal_gb: gigabytes(wal, "written:")?,
		compaction_written_gb,
		compaction_read_gb,
	})
}

/// Parses one column's cumulative compaction bytes written and read.
fn compaction(stats: &str) -> Result<Compaction> {
	let cumulative = line(stats, "Cumulative compaction:")?;

	Ok((gigabytes(cumulative, "GB write")?, gigabytes(cumulative, "GB read")?))
}

/// Formats the counters' growth from `before` to `after`, per event where it is
/// a count.
pub(crate) fn growth_fields(before: &Counts, after: &Counts, events: usize) -> String {
	let events = float(u64::try_from(events).unwrap_or(u64::MAX)).max(1.0);
	let per_event = |from: u64, to: u64| float(to.saturating_sub(from)) / events;

	format!(
		"keys_per_event={:.1} writes_per_event={:.1} groups_per_event={:.1} ingest_gb={:.2} \
		 wal_gb={:.2} compaction_write_gb={:.2} compaction_read_gb={:.2}",
		per_event(before.keys, after.keys),
		per_event(before.writes, after.writes),
		per_event(before.groups, after.groups),
		after.ingest_gb - before.ingest_gb,
		after.wal_gb - before.wal_gb,
		after.compaction_written_gb - before.compaction_written_gb,
		after.compaction_read_gb - before.compaction_read_gb,
	)
}

/// Returns the rest of the first statistics line starting with `prefix`.
fn line<'a>(stats: &'a str, prefix: &str) -> Result<&'a str> {
	stats
		.lines()
		.find_map(|line| line.trim_start().strip_prefix(prefix))
		.ok_or_else(|| err!("Database statistics lack a {prefix:?} line."))
}

/// Parses the count printed just before `label`, as in `1234 writes` or `12K
/// keys`.
///
/// RocksDB prints counts of ten thousand and more in thousands, millions or
/// billions, so those are exact only to that unit.
fn count(line: &str, label: &str) -> Result<u64> {
	let printed = line
		.split(", ")
		.find_map(|field| field.trim().strip_suffix(label))
		.map(str::trim)
		.ok_or_else(|| err!("Statistics line {line:?} lacks {label:?}."))?;

	let scale: u64 = match printed.chars().last() {
		| Some('K') => 1_000,
		| Some('M') => 1_000_000,
		| Some('G') => 1_000_000_000,
		| _ => 1,
	};

	let count: u64 = printed
		.trim_end_matches(['K', 'M', 'G'])
		.parse()?;

	Ok(count.saturating_mul(scale))
}

/// Parses the gigabytes printed after `label`, as in `written: 0.12 GB`, or
/// before it, as in `0.12 GB write`.
fn gigabytes(line: &str, label: &str) -> Result<f64> {
	let printed = line
		.split(", ")
		.find_map(|field| {
			let field = field.trim();

			field
				.strip_prefix(label)
				.and_then(|rest| rest.trim().strip_suffix("GB"))
				.or_else(|| field.strip_suffix(label))
		})
		.map(str::trim)
		.ok_or_else(|| err!("Statistics line {line:?} lacks {label:?}."))?;

	Ok(printed.parse()?)
}

/// Formats this process's peak resident memory, in kilobytes.
///
/// It reads `VmHWM` from Linux's `/proc/self/status`.
pub(crate) fn peak_rss_field() -> Result<String> {
	let status = read_to_string("/proc/self/status")?;
	let kilobytes = status
		.lines()
		.find_map(|line| line.strip_prefix("VmHWM:"))
		.and_then(|value| value.trim().strip_suffix("kB"))
		.map(str::trim)
		.ok_or_else(|| err!("/proc/self/status lacks VmHWM."))?;

	Ok(format!("peak_rss_kb={kilobytes}"))
}

/// Formats the obligation maps' records and tombstones, then the obligation
/// runner's counters.
///
/// Each map reports its rows, its memtables' entries and deletes, and its
/// tables' deletes. A server without obligations reports `obligations=absent`.
/// A workload reads these once, after its effects settle.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn obligation_fields(services: &Services) -> Result<String> {
	let Some(records) = obligation_records(services)? else {
		return Ok("obligations=absent".to_owned());
	};

	let records = map_fields(records, "obligation").await?;
	let parked = map_fields(services.db.get(PARKED)?, "parked").await?;
	let usage = services.memory_usage().await?;
	let counters = usage.lines().filter_map(counter);

	if counters.clone().next().is_none() {
		return Err!("The memory report lacks the obligation counters.");
	}

	let counters =
		counters.format_with(" ", |(name, value), field| field(&format_args!("{name}={value}")));

	Ok(format!("{records} {parked} {counters}"))
}

/// Returns the map of outstanding obligation records, or `None` on a server
/// without obligations.
pub(crate) fn obligation_records(services: &Services) -> Result<ObligationRecords<'_>> {
	services.db.get(RECORDS).optional()
}

/// Formats one map's rows, its memtables' entries and deletes, and its tables'
/// deletes, each field named after `label`.
#[tracing::instrument(level = "debug", skip_all)]
async fn map_fields(map: &Arc<Map>, label: &str) -> Result<String> {
	let entries = memtable_count(map, MEMTABLE_ENTRIES)?;
	let Tombstones { memtable, tables } = tombstones(map)?;

	// Counted last: a scan over tombstones can schedule the map's flush.
	let rows = map.count().await;
	let fields = format!(
		"{label}_rows={rows} {label}_memtable_entries={entries} \
		 {label}_memtable_deletes={memtable} {label}_table_deletes={tables}"
	);

	Ok(fields)
}

/// Reads a map's tombstones from its properties alone, scanning nothing.
///
/// The backlog observer reads them before its first poll: its emptiness check
/// scans from the map's head over the tombstones, and a long enough scan
/// schedules the map's flush.
pub(crate) fn tombstones(map: &Arc<Map>) -> Result<Tombstones> {
	let memtable = memtable_count(map, MEMTABLE_DELETES)?;
	let summary = map.property("rocksdb.aggregated-table-properties")?;
	let tables = table_property(&summary, "# deletions")?;

	Ok(Tombstones { memtable, tables })
}

fn memtable_count(map: &Arc<Map>, names: MemtableProperties) -> Result<u64> {
	names.into_iter().try_fold(0, |sum: u64, name| {
		map.property_integer(name)
			.map(|count| sum.saturating_add(count))
	})
}

/// Parses the count `name` carries in a table properties summary, as in
/// `# deletions=12`.
fn table_property(summary: &str, name: &str) -> Result<u64> {
	let printed = summary
		.split("; ")
		.find_map(|field| field.strip_prefix(name)?.strip_prefix('='))
		.ok_or_else(|| err!("Table properties lack {name:?}."))?;

	Ok(printed.parse()?)
}

/// Reads one `- obligation_<counter>: <value>` line of the memory report as the
/// counter's name and value.
fn counter(line: &str) -> Option<(&str, &str)> {
	line.strip_prefix("- ")?
		.split_once(": ")
		.filter(|(name, _)| name.starts_with("obligation_"))
}

/// Formats how long after the last append's return the obligation backlog
/// drained, then the record map's tombstones read after the load and before the
/// first poll.
///
/// A server without obligations, or a run with no append, reports a zero
/// backlog; the former reports no tombstones.
pub(crate) fn backlog_fields(last_return: Option<Instant>, backlog: &Backlog) -> String {
	let backlog_us = micros_after(last_return, backlog.drained);

	match &backlog.load_end {
		| None => format!("backlog_us={backlog_us}"),
		| Some(Tombstones { memtable, tables }) => format!(
			"backlog_us={backlog_us} obligation_load_memtable_deletes={memtable} \
			 obligation_load_table_deletes={tables}"
		),
	}
}

/// Splits the holds of permits both dispatched and retired inside a window
/// into those numbered in `ids` and the others.
///
/// A dispatch at `from` or a retirement at `to` counts as inside.
pub(crate) fn split_holds_within(
	holds: &Holds,
	from: Instant,
	to: Instant,
	ids: &BTreeSet<u64>,
) -> (Vec<Hold>, Vec<Hold>) {
	let dispatched_after = |hold: &Hold| {
		hold.retired
			.checked_sub(hold.held)
			.is_some_and(|dispatched| dispatched >= from)
	};

	holds
		.lock()
		.expect("locked")
		.iter()
		.filter(|hold| hold.retired <= to && dispatched_after(hold))
		.copied()
		.partition(|hold| ids.contains(&hold.id))
}

/// Returns the time from the first dispatch to the last retirement of `holds`,
/// in microseconds.
///
/// No holds give zero.
pub(crate) fn hold_span<'a, Permits>(holds: Permits) -> u128
where
	Permits: IntoIterator<Item = &'a Hold>,
{
	let (first, last) = holds
		.into_iter()
		.fold((None, None), |(first, last): Span, hold| {
			let dispatched = hold.retired.checked_sub(hold.held);

			(first.into_iter().chain(dispatched).min(), last.max(Some(hold.retired)))
		});

	first
		.zip(last)
		.map_or(0, |(first, last)| last.saturating_duration_since(first).as_micros())
}

/// Splits a forced replay's member permits into the longest hold and the
/// staging's span.
///
/// A replay holds its oldest permit to its write and drops each later one as
/// its member stages, so the span runs from the first dispatch to the last
/// retirement among all but the longest held. Fewer than two holds give a zero
/// span.
pub(crate) fn staging(holds: &[Hold]) -> Staging {
	let longest = holds
		.iter()
		.enumerate()
		.max_by_key(|(_, hold)| hold.held);

	let first = holds
		.iter()
		.filter_map(|hold| hold.retired.checked_sub(hold.held))
		.min();

	let staged = holds
		.iter()
		.enumerate()
		.filter(|&(index, _)| longest.is_none_or(|(held_longest, _)| index != held_longest))
		.map(|(_, hold)| hold.retired);

	Staging {
		longest_us: longest.map_or(0, |(_, hold)| hold.held.as_micros()),
		staged_us: micros_after(first, staged),
	}
}

/// Returns how long after `reference` the last of `instants` came, in
/// microseconds.
///
/// No reference, no instants, or none after `reference` give zero.
pub(crate) fn micros_after(
	reference: Option<Instant>,
	instants: impl IntoIterator<Item = Instant>,
) -> u128 {
	let Some(reference) = reference else {
		return 0;
	};

	instants.into_iter().max().map_or(0, |last| {
		last.saturating_duration_since(reference)
			.as_micros()
	})
}

/// Converts a count to a float, saturating at `u32::MAX`.
///
/// Every count past that reports the same value; no workload comes near it.
fn float(value: u64) -> f64 {
	u32::try_from(value).map_or_else(|_| f64::from(u32::MAX), f64::from)
}
