//! Stores and evaluates per-server federation reachability.
//!
//! Each failure is a blind write keyed by `(server, bucket)`, with repeated
//! failures in one window deliberately coalescing; current row values retain
//! the classification and exact failure time. A scan derives the latest
//! anchor and the bucket span of the current streak before applying the retry
//! curve; a failure later than a retry would have come starts a new streak.
//! Successful outbound or inbound contact clears the server's failures, but not
//! a retry deadline it named that is still running. The bucket width comes from
//! `sending.timeout`, keeping this gate aligned with sender backoff.

use std::{
	collections::BTreeMap,
	iter::once,
	time::{Duration, SystemTime, UNIX_EPOCH},
};

use futures::{Stream, StreamExt};
use http::StatusCode;
use ruma::{
	OwnedServerName, ServerName,
	api::error::{ErrorBody, ErrorKind},
};
use tuwunel_core::{
	Error,
	arrayvec::ArrayVec,
	implement,
	utils::{
		stream::{ReadyExt, TryIgnore},
		time::now_secs,
	},
};
use tuwunel_database::Interfix;

/// Caps peer-status backoff delays.
///
/// The duration matches the 24-hour default of `sender_retry_backoff_limit`.
pub(super) const MAX_BACKOFF: Duration = Duration::from_hours(24);

/// Allows for finding a server before a retry can fail.
///
/// Resolution runs ahead of the send and is not covered by `sending.timeout`.
const DISCOVERY_ALLOWANCE: Duration = Duration::from_mins(5);

/// Age at which a peer's newest failure is no longer reported.
///
/// It exceeds the 48 hours a jittered retry can wait, so a dead server that is
/// still tried stays listed. It equals the store's `ttl`, which alone is no
/// limit: compaction drops whole files, and a row can outlive it.
const REPORT_EXPIRY: Duration = Duration::from_hours(72);

/// Encoded failure row.
///
/// A classification byte, the failure instant, then an optional retry
/// deadline; each later field is an additive tail older readers ignore.
type FailureRow = ArrayVec<u8, 17>;

type Row<'a> = ((&'a ServerName, u64), &'a [u8]);

type Run = (OwnedServerName, Streak);

/// Summaries of every peer, built in one pass over the store.
///
/// Rows group by server, so the run at hand is complete, and gets its summary,
/// once another server's row or the end of the scan follows it.
type Summaries = (BTreeMap<OwnedServerName, PeerBackoff>, Option<Run>);

/// Permanence classification supplied alongside a failure.
///
/// The classification selects either the retry curve or the maximum backoff.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Classification {
	/// Marks a failure that may recover on a later attempt.
	#[default]
	Transient,

	/// Marks a peer as unavailable for the maximum backoff duration.
	Permanent,
}

impl Classification {
	/// Unknown bytes downgrade to `Transient`; a future encoding can only
	/// soften a verdict, never wrongly escalate one against an old binary.
	#[inline]
	#[must_use]
	fn from_byte(byte: u8) -> Self {
		match byte {
			| 1 => Self::Permanent,
			| _ => Self::Transient,
		}
	}
}

impl From<Classification> for u8 {
	#[inline]
	fn from(c: Classification) -> Self {
		match c {
			| Classification::Transient => 0,
			| Classification::Permanent => 1,
		}
	}
}

/// Verdict returned by [`super::Service::should_attempt`].
///
/// Callers can attempt immediately, defer until a deadline, or retain an
/// eligible peer behind preferred candidates.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShouldAttempt {
	/// Allows the peer to be attempted immediately.
	Yes,

	/// Defers the peer until its current backoff expires.
	No {
		/// Earliest wall-clock time at which another attempt is allowed.
		earliest_retry: SystemTime,
	},

	/// Eligible but should be sorted to the back of any candidate list
	/// rather than skipped outright.
	Deprioritize,
}

/// Latest-failure state feeding the pure [`attempt_verdict`] decision.
///
/// Time values are injected as epoch seconds so the retry decision is
/// deterministic in tests.
pub(super) struct Backoff {
	/// Classification of the newest surviving failure.
	pub(super) class: Classification,

	/// Failure instant the delay is measured from (seconds since the epoch).
	pub(super) anchor_secs: u64,

	/// Number of failure windows the streak spans.
	pub(super) streak: u32,

	/// Current time (seconds since the epoch); injected for testability.
	pub(super) now: u64,

	/// Width of one coalescing window in seconds.
	pub(super) window_secs: u64,

	/// Initial delay applied to a lone transient failure.
	pub(super) grace_secs: u64,

	/// Deadline the peer asked us to wait for (seconds since the epoch).
	pub(super) retry_until: Option<u64>,
}

/// Fold state accumulated over one server's failure rows.
///
/// Rows are folded in key order, retaining both ends of the streak's bucket
/// span while the newest row supplies the class and anchor.
#[derive(Clone, Copy)]
pub(super) struct Streak {
	/// Classification of the newest row.
	pub(super) class: Classification,

	/// Recorded failure instant of the newest row in epoch seconds.
	pub(super) anchor_secs: u64,

	/// Oldest bucket included in the streak.
	pub(super) oldest_bucket: u64,

	/// Newest bucket included in the streak.
	pub(super) latest_bucket: u64,

	/// Latest retry deadline carried by any row of the streak.
	pub(super) retry_until: Option<u64>,

	/// Whether a failure row was folded; deadline rows alone leave it unset.
	pub(super) failed: bool,
}

/// Summarizes a peer's current failure streak for administration.
///
/// The anchor and oldest values are Unix epoch seconds; `delay_secs` is the
/// retry duration applied from the anchor.
#[derive(Clone, Copy, Debug)]
pub struct PeerBackoff {
	/// Classification of the newest surviving failure.
	pub class: Classification,

	/// Newest failure instant, the backoff anchor.
	pub anchor_secs: u64,

	/// Start of the streak's oldest failure bucket.
	pub oldest_secs: u64,

	/// Backoff delay measured from the anchor.
	pub delay_secs: u64,
}

/// Clears recorded failures after a successful outbound request.
///
/// The next attempt is immediately eligible unless the peer named a retry
/// deadline that is still running. A request sent before the peer named it can
/// succeed after it, and the deadline still stands.
#[implement(super::Service)]
pub async fn record_success(&self, server: &ServerName) { self.clear_failures(server).await; }

/// Clears failure rows after a peer proves reachable through inbound activity.
///
/// The return value reports whether any were removed, allowing the caller to
/// flush only after a change. A retry deadline still running is no failure and
/// stays, and a healthy-peer miss writes no tombstone.
#[implement(super::Service)]
#[tracing::instrument(
	level = "trace",
	skip(self),
	fields(
		%server,
	),
)]
pub async fn note_peer_alive(&self, server: &ServerName) -> bool {
	self.clear_failures(server).await
}

/// Removes a peer's failure rows and any retry deadline already past, returning
/// whether a row went.
///
/// A deadline still running stays, since reachability says nothing of when the
/// peer asked to be retried. Only rows read are removed, so a peer with none
/// writes nothing. Removal by key also deletes a failure or deadline written
/// since the read, which can end a deadline less than one bucket early.
#[implement(super::Service)]
async fn clear_failures(&self, server: &ServerName) -> bool {
	let now = now_secs();
	let removed = self
		.statuses
		.stream_prefix_raw(&(server, Interfix))
		.ignore_err()
		.ready_filter(|&(_, value)| retry_until_secs(value).is_none_or(|until| until <= now))
		.map(|(key, _)| self.statuses.remove(key))
		.count()
		.await;

	removed > 0
}

/// Clears every row of a peer on an operator's reset, a retry deadline still
/// running included.
///
/// The return value reports whether any row was present, and a peer with none
/// writes no tombstone.
#[implement(super::Service)]
#[tracing::instrument(
	level = "debug",
	skip(self),
	fields(
		%server,
	),
)]
pub async fn reset_peer(&self, server: &ServerName) -> bool {
	let sad = self.peer_has_failures(server).await;

	if sad {
		self.statuses
			.del_prefix(&(server, Interfix))
			.await;
	}

	sad
}

/// Reports whether the reachability store holds a failure row for a peer.
///
/// Database errors are ignored and therefore behave like an empty prefix.
#[implement(super::Service)]
#[tracing::instrument(
	level = "trace",
	skip(self),
	fields(
		%server,
	),
)]
pub async fn peer_has_failures(&self, server: &ServerName) -> bool {
	self.statuses
		.stream_prefix_raw(&(server, Interfix))
		.ignore_err()
		.ready_any(|_| true)
		.await
}

/// Records one classified failure in the peer's current time bucket.
///
/// Repeated failures in the same bucket overwrite the same row. The value also
/// stores the exact failure instant while remaining compatible with old rows.
#[implement(super::Service)]
pub fn record_failure(&self, server: &ServerName, classification: Classification) {
	let value = failure_row(classification, now_secs(), None);

	self.statuses
		.put_raw((server, self.current_bucket()), value);
}

/// Records a deadline a peer asked not to be retried before (seconds since the
/// epoch).
///
/// The deadline is a row of its own, keyed by the first bucket that starts after
/// it: a failure is written to that bucket only once the deadline has passed,
/// so no failure write drops a deadline still running. The peer chose it, so it
/// is clamped to [`MAX_BACKOFF`] from now.
///
/// It holds back every request to the peer until it passes. A later write naming
/// a sooner deadline in the same bucket replaces it, so the peer may be asked
/// again less than one bucket early.
#[implement(super::Service)]
pub fn record_retry_after(&self, server: &ServerName, retry_until: u64) {
	let now = now_secs();
	let retry_until = retry_until.clamp(now, now.saturating_add(MAX_BACKOFF.as_secs()));
	let bucket = self.bucket_of(retry_until).saturating_add(1);
	let value = failure_row(Classification::Transient, now, Some(retry_until));

	self.statuses.put_raw((server, bucket), value);
}

/// Determines whether a federation request should currently target a peer.
///
/// A peer without readable failure rows is immediately eligible. Otherwise the
/// verdict is derived from its newest failure and the span of its streak.
#[implement(super::Service)]
#[tracing::instrument(skip(self), fields(%server), level = "trace")]
pub async fn should_attempt(&self, server: &ServerName) -> ShouldAttempt {
	let Some(streak) = self.peer_streak(server).await else {
		return ShouldAttempt::Yes;
	};

	attempt_verdict(&self.backoff(streak))
}

/// Returns the current admin-facing backoff summary for one server.
///
/// The result is `None` when the peer has no readable failure rows, or when its
/// newest failure is older than [`REPORT_EXPIRY`].
#[implement(super::Service)]
pub async fn peer_backoff(&self, server: &ServerName) -> Option<PeerBackoff> {
	self.peer_streak(server)
		.await
		.and_then(|streak| self.peer_backoff_from(streak))
}

/// Returns the backoff summary [`super::Service::peer_backoff`] gives, for every
/// peer that has one.
///
/// The store is scanned once. Rows group by server on disk, so each contiguous
/// run of buckets is folded in place; database errors are skipped.
#[implement(super::Service)]
pub async fn peer_backoffs(&self) -> BTreeMap<OwnedServerName, PeerBackoff> {
	let window_secs = self.window_secs;
	let grace_secs = self.grace.as_secs();
	let fold = |streak: Option<Streak>, bucket: u64, value: &[u8]| {
		fold_streak(window_secs, grace_secs, streak, bucket, value)
	};

	let finish = |(mut summaries, run): Summaries| {
		summaries.extend(
			run.and_then(|(server, streak)| Some((server, self.peer_backoff_from(streak)?))),
		);

		summaries
	};

	let step = |(summaries, run): Summaries, ((server, bucket), value): Row<'_>| match run {
		| Some((last, streak)) if *last == *server =>
			(summaries, Some((last, fold(Some(streak), bucket, value)))),
		| run => (finish((summaries, run)), Some((server.to_owned(), fold(None, bucket, value)))),
	};

	let scanned = self
		.statuses
		.stream()
		.ignore_err()
		.ready_fold((BTreeMap::new(), None), step)
		.await;

	finish(scanned)
}

/// Streams one tuple per readable peer-status failure bucket.
///
/// Items are ordered by `(server, bucket_start)` for the admin snapshot table.
/// Borrowed server names are cursor-backed and remain valid only until the next
/// poll. Database and key-decoding errors are skipped; malformed values decode
/// as transient failures, and retry deadlines, which name no failure, are left
/// out.
#[implement(super::Service)]
pub fn peer_snapshot(
	&self,
) -> impl Stream<Item = (&ServerName, SystemTime, Classification)> + Send + '_ {
	self.statuses
		.stream()
		.ignore_err()
		.ready_filter(|(_, value): &((&ServerName, u64), &[u8])| {
			retry_until_secs(value).is_none()
		})
		.map(move |((server, bucket), value): ((&ServerName, u64), &[u8])| {
			(server, self.bucket_start(bucket), classify(value))
		})
}

#[implement(super::Service)]
#[inline]
#[must_use]
fn current_bucket(&self) -> u64 { self.bucket_of(now_secs()) }

/// The bucket holding the instant `secs` (seconds since the epoch).
///
/// Buckets are `window_secs` wide and numbered from the epoch.
#[implement(super::Service)]
#[inline]
#[must_use]
fn bucket_of(&self, secs: u64) -> u64 { bucket_at(self.window_secs, secs) }

#[inline]
#[must_use]
fn bucket_at(window_secs: u64, secs: u64) -> u64 {
	secs.checked_div(window_secs.max(1)).unwrap_or(0)
}

/// Wall-clock instant at the start of `bucket`.
#[implement(super::Service)]
#[inline]
#[must_use]
fn bucket_start(&self, bucket: u64) -> SystemTime {
	let offset = bucket.saturating_mul(self.window_secs);

	UNIX_EPOCH
		.checked_add(Duration::from_secs(offset))
		.unwrap_or(UNIX_EPOCH)
}

/// Folds a server's failure rows into its streak, `None` when it has none.
#[implement(super::Service)]
async fn peer_streak(&self, server: &ServerName) -> Option<Streak> {
	let window_secs = self.window_secs;
	let grace_secs = self.grace.as_secs();

	self.statuses
		.stream_prefix(&(server, Interfix))
		.ignore_err()
		.ready_fold(None, |state, ((_, bucket), value): ((&ServerName, u64), &[u8])| {
			Some(fold_streak(window_secs, grace_secs, state, bucket, value))
		})
		.await
}

#[implement(super::Service)]
fn backoff(&self, streak: Streak) -> Backoff {
	streak.backoff(now_secs(), self.window_secs, self.grace.as_secs())
}

/// Projects a failure streak onto the admin-facing summary.
///
/// A streak whose newest failure is past [`REPORT_EXPIRY`] has none. The retry
/// gate needs no such check, since the delay of that streak is long over.
#[implement(super::Service)]
fn peer_backoff_from(&self, streak: Streak) -> Option<PeerBackoff> {
	let backoff = self.backoff(streak);
	let age_secs = backoff.now.saturating_sub(streak.anchor_secs);
	let delay_secs = backoff
		.earliest_secs()
		.saturating_sub(streak.anchor_secs);

	let oldest_secs = streak
		.oldest_bucket
		.saturating_mul(self.window_secs);

	age_secs
		.le(&REPORT_EXPIRY.as_secs())
		.then_some(PeerBackoff {
			class: streak.class,
			anchor_secs: streak.anchor_secs,
			oldest_secs,
			delay_secs,
		})
}

/// Computes a retry verdict from a peer's latest failure state.
///
/// The peer becomes attemptable once the selected delay past the anchor, and
/// any deadline the peer asked for, have elapsed. Overflow while constructing
/// the wall-clock deadline falls back to the current time.
#[must_use]
pub(super) fn attempt_verdict(backoff: &Backoff) -> ShouldAttempt {
	let earliest_secs = backoff.earliest_secs();

	if backoff.now >= earliest_secs {
		return ShouldAttempt::Yes;
	}

	ShouldAttempt::No {
		earliest_retry: UNIX_EPOCH
			.checked_add(Duration::from_secs(earliest_secs))
			.unwrap_or_else(SystemTime::now),
	}
}

/// Returns the first instant (seconds since the epoch) another attempt is
/// allowed.
///
/// That is the retry delay past the anchor, or the deadline the peer asked for
/// when that is later.
#[implement(Backoff)]
#[must_use]
pub(super) fn earliest_secs(&self) -> u64 {
	self.anchor_secs
		.saturating_add(self.delay_secs())
		.max(self.retry_until.unwrap_or_default())
}

/// Calculates the bounded retry delay for this failure state.
///
/// Permanent failures use [`MAX_BACKOFF`]. A lone transient failure uses the
/// configured grace tier when enabled; larger streaks follow the saturating
/// `window * streak^2` curve and cap at the same maximum.
#[implement(Backoff)]
#[must_use]
pub(super) fn delay_secs(&self) -> u64 {
	let max_backoff = MAX_BACKOFF.as_secs();

	match self.class {
		| Classification::Permanent => max_backoff,
		| Classification::Transient if self.streak <= 1 && self.grace_secs != 0 =>
			self.grace_secs.min(max_backoff),
		| Classification::Transient => self
			.window_secs
			.saturating_mul(u64::from(self.streak))
			.saturating_mul(u64::from(self.streak))
			.min(max_backoff),
	}
}

/// Folds one row into a server's running streak.
///
/// The newest failure supplies the class and anchor. The streak keeps its oldest
/// bucket unless that failure came later than a retry of the one before it would
/// have: nothing was asked in between, so a new streak starts. A deadline row is
/// keyed past its deadline rather than by when it was written, so it contributes
/// only its deadline; the latest deadline of any row survives.
///
/// A row's key counts buckets of the `sending.timeout` it was written under. When
/// the row records the failure's instant, its bucket is worked out anew from that.
/// A failure older than the newest one read, its key out of order, is ignored.
#[must_use]
pub(super) fn fold_streak(
	window_secs: u64,
	grace_secs: u64,
	state: Option<Streak>,
	bucket: u64,
	value: &[u8],
) -> Streak {
	let deadline = retry_until_secs(value);
	let anchor_secs = failure_secs(value).unwrap_or_else(|| bucket.saturating_mul(window_secs));
	let retry_until = state
		.and_then(|streak| streak.retry_until)
		.max(deadline);

	if deadline.is_some() {
		return state.map_or_else(
			|| deadline_streak(window_secs, anchor_secs, retry_until),
			|streak| Streak { retry_until, ..streak },
		);
	}

	let failures = state.filter(|streak| streak.failed);

	if let Some(newest) = failures.filter(|streak| anchor_secs < streak.anchor_secs) {
		return Streak { retry_until, ..newest };
	}

	let bucket = bucket_at(window_secs, anchor_secs);
	let oldest_bucket = failures
		.filter(|streak| anchor_secs <= streak.latest_retry_secs(window_secs, grace_secs))
		.map_or(bucket, |streak| streak.oldest_bucket);

	Streak {
		class: classify(value),
		anchor_secs,
		oldest_bucket,
		latest_bucket: bucket,
		retry_until,
		failed: true,
	}
}

/// Returns the latest instant (seconds since the epoch) a retry of the newest
/// failure can itself be recorded as failed.
///
/// The sender's jitter at most doubles the delay. It can add a few seconds more
/// to the shortest delays, which the discovery allowance covers. The attempt then
/// has to find the server and may run for `sending.timeout`, which is the window.
#[implement(Streak)]
#[must_use]
pub(super) fn latest_retry_secs(&self, window_secs: u64, grace_secs: u64) -> u64 {
	let earliest_secs = self
		.backoff(self.anchor_secs, window_secs, grace_secs)
		.earliest_secs();

	let delay_secs = earliest_secs.saturating_sub(self.anchor_secs);

	earliest_secs
		.saturating_add(delay_secs)
		.saturating_add(DISCOVERY_ALLOWANCE.as_secs())
		.saturating_add(window_secs)
}

#[implement(Streak)]
#[must_use]
pub(super) fn backoff(&self, now: u64, window_secs: u64, grace_secs: u64) -> Backoff {
	let span = self
		.latest_bucket
		.saturating_sub(self.oldest_bucket)
		.saturating_add(1);

	Backoff {
		class: self.class,
		anchor_secs: self.anchor_secs,
		streak: u32::try_from(span).unwrap_or(u32::MAX),
		now,
		window_secs,
		grace_secs,
		retry_until: self.retry_until,
	}
}

/// A streak holding only a retry deadline.
///
/// It is anchored and bucketed at the instant the deadline was written, not at
/// the bucket past the deadline that keys its row.
fn deadline_streak(window_secs: u64, written_secs: u64, retry_until: Option<u64>) -> Streak {
	let bucket = bucket_at(window_secs, written_secs);

	Streak {
		class: Classification::Transient,
		anchor_secs: written_secs,
		oldest_bucket: bucket,
		latest_bucket: bucket,
		retry_until,
		failed: false,
	}
}

/// Encodes a failure row.
///
/// Binaries predating the retry deadline read only its first nine bytes.
#[must_use]
pub(super) fn failure_row(
	class: Classification,
	failure_secs: u64,
	retry_until: Option<u64>,
) -> FailureRow {
	once(u8::from(class))
		.chain(failure_secs.to_be_bytes())
		.chain(retry_until.into_iter().flat_map(u64::to_be_bytes))
		.collect()
}

#[inline]
#[must_use]
/// Decodes the classification byte from a peer-status value.
///
/// Missing and unrecognized bytes are treated as transient failures for
/// compatibility with old or malformed rows.
pub(super) fn classify(bytes: &[u8]) -> Classification {
	bytes
		.first()
		.copied()
		.map_or(Classification::Transient, Classification::from_byte)
}

/// Decodes the recorded failure instant in seconds since the epoch.
///
/// Old single-byte rows and truncated values carry no timestamp and yield
/// `None`.
#[must_use]
pub(super) fn failure_secs(bytes: &[u8]) -> Option<u64> {
	bytes
		.get(1..9)
		.and_then(|tail| tail.try_into().ok())
		.map(u64::from_be_bytes)
}

/// Decodes the retry deadline a peer asked for, in seconds since the epoch.
///
/// Rows without the tail, and truncated values, yield `None`.
#[must_use]
pub(super) fn retry_until_secs(bytes: &[u8]) -> Option<u64> {
	bytes
		.get(9..17)
		.and_then(|tail| tail.try_into().ok())
		.map(u64::from_be_bytes)
}

/// Whether a failed federation attempt is a content rejection from a reachable
/// peer, the one failure of a sent request the peer-reachability store does not
/// record.
///
/// A caller that retries the same request cannot learn of such a rejection
/// from peer backoff and has to report it itself.
#[must_use]
pub fn is_content_rejection(error: &Error) -> bool { classify_error(error).is_none() }

/// Classifies a failed federation attempt for the peer-reachability store.
///
/// A content-level 4xx proves the peer reachable and returns `None`; 5xx, 429,
/// non-JSON responses, and transport failures are transient. A received 410 is
/// treated as a permanent proxy-level signal that the peer is gone. A 5xx that
/// calls media too large or not uploaded yet proves the peer reachable, and so
/// does a body too large to read.
#[must_use]
pub(super) fn classify_error(error: &Error) -> Option<Classification> {
	let response = match error {
		| Error::Federation(_, response) => response,
		| Error::ResponseTooLarge(_) => return None,
		| _ => return Some(Classification::Transient),
	};

	let status = response.status_code;

	match status {
		| _ if status == StatusCode::GONE => Some(Classification::Permanent),
		| _ if status == StatusCode::TOO_MANY_REQUESTS => Some(Classification::Transient),
		| _ if matches!(error.kind(), ErrorKind::NotYetUploaded | ErrorKind::TooLarge) => None,
		| _ if status.is_server_error() => Some(Classification::Transient),
		| _ if matches!(response.body, ErrorBody::NotJson { .. }) =>
			Some(Classification::Transient),
		| _ => None,
	}
}
