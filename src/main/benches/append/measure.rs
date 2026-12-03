//! Reports the workloads' percentiles, count permit holds and the store's
//! write counters.
//!
//! Every permit the server dispatches while a workload runs is timed, its own
//! and those of other writes alike. A workload tells its events' holds apart
//! by their counts, which are the events' sequence numbers.

use std::{
	collections::BTreeSet,
	fs::read_to_string,
	sync::{Arc, Mutex},
	time::{Duration, Instant},
};

use tuwunel_core::{
	Result, err,
	itertools::{
		Either::{Left, Right},
		Itertools,
	},
	utils::two_phase_counter::HoldObserver,
};
use tuwunel_service::Services;

/// Each latency field reports these nearest-rank percentiles, per mille, under
/// their labels.
const PERCENTILES: [(usize, &str); 4] = [(500, "50"), (950, "95"), (990, "99"), (999, "999")];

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

/// A span's fold carries the earliest dispatch and the latest retirement.
type Span = (Option<Instant>, Option<Instant>);

/// Compaction's bytes written and read, in gigabytes.
type Compaction = (f64, f64);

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
pub(crate) fn split_holds(holds: &Holds, ids: &BTreeSet<u64>) -> (Vec<Duration>, Vec<Duration>) {
	holds
		.lock()
		.expect("locked")
		.iter()
		.partition_map(|hold| {
			if ids.contains(&hold.id) {
				Left(hold.held)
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
	let percentiles = PERCENTILES
		.iter()
		.format_with(" ", |&(per_mille, label), field| {
			let micros = micros(sorted.as_slice(), per_mille);

			field(&format_args!("{name}_p{label}_us={micros}"))
		});

	format!("{name}_n={} {percentiles}", sorted.len())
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

/// Returns how long after `reference` the last of `instants` came, in
/// microseconds.
///
/// No instants, or none after `reference`, give zero.
pub(crate) fn micros_after(
	reference: Instant,
	instants: impl IntoIterator<Item = Instant>,
) -> u128 {
	instants.into_iter().max().map_or(0, |last| {
		last.saturating_duration_since(reference)
			.as_micros()
	})
}

/// Returns the holds of permits both dispatched and retired inside a window.
pub(crate) fn holds_within(holds: &Holds, from: Instant, to: Instant) -> Vec<Hold> {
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
		.collect()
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

/// Converts a count to a float, saturating at `u32::MAX`.
///
/// Every count past that reports the same value; no workload comes near it.
fn float(value: u64) -> f64 {
	u32::try_from(value).map_or_else(|_| f64::from(u32::MAX), f64::from)
}
