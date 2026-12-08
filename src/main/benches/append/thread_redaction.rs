//! Redacts the oldest replies of a long thread, each beside a read receipt.
//!
//! A public room holds a thousand local members, 32 of them readers with
//! access tokens. Before the load the creator starts a thread and sends 1,024
//! replies to it, each a text that notifies every other member under the
//! default rules. Then 32 plain members, the walkers, read the room on its
//! main timeline, leaving the thread unread; nobody else reads.
//!
//! The load redacts the 32 oldest replies in turn, so each target keeps at
//! least 992 later replies, just under the default budget of a redaction's
//! thread scans. Each redaction scans those replies for every walker and skips
//! the scan for the unread members; the thread counts of the walkers and of
//! one unread member must each fall by one per target. Beside each redaction a
//! reader of its own posts a read receipt for the room's latest event. After
//! the load the obligation backlog, if the server keeps one, drains; the
//! store's counts are per redaction, the receipts' writes included.

use std::{
	collections::BTreeSet,
	iter::once,
	sync::Arc,
	time::{Duration, Instant},
};

use futures::{
	FutureExt, Stream, StreamExt, TryFutureExt, TryStreamExt, future::try_join,
	stream::try_unfold,
};
use serde_json::json;
use tuwunel_core::{
	Err, Result, err,
	itertools::{Itertools, process_results},
	ruma::{
		EventId, OwnedEventId, OwnedRoomId, OwnedUserId, UserId,
		events::room::message::RoomMessageEventContent,
	},
	smallstr::SmallString,
	utils::{
		FutureBoolExt,
		stream::{IterStream, ReadyExt, TryBroadbandExt, WidebandExt},
		string::format_small_string,
	},
};
use tuwunel_matrix::pdu::{PduBuilder, PduCount};
use tuwunel_service::Services;

use crate::{
	client::{Client, register},
	join_one,
	large_thread::{Replies, replies},
	measure::{
		OwnHolds, backlog_fields, between, growth_fields, latency_fields, latency_max_fields,
		obligation_fields, observe_holds, peak_rss_field, read_counts, split_holds_by_id,
		throughput_fields, window,
	},
	observe::{observe_backlog, redacted},
	room::{
		Appended, append_event, create_room, create_user, join_room, redaction, timed_append,
	},
	spawn_all,
};

/// The fixture's plain accounts.
///
/// With the creator and the readers they make the room's thousand members.
const ACCOUNTS: usize = 967;

const READERS: usize = 32;

/// The plain accounts that read the room past every reply before the load.
///
/// Each holds a main-timeline stamp and no thread stamp, so every redaction
/// walks the thread's later replies for it.
const WALKERS: usize = 32;

/// The index of the plain account whose thread count stands for the unread
/// members.
///
/// The last account lies outside the walkers and reads nothing.
const UNREAD: usize = ACCOUNTS - 1;

/// Each reply notifies every member but the creator.
const REPLIES: usize = 1024;

/// The load redacts the oldest replies, one beside each reader's receipt.
const TARGETS: usize = READERS;

/// Every target keeps at least this many later replies, just under the
/// default budget of each thread scan a redaction runs.
const FEWEST_LATER: usize = REPLIES - TARGETS;

/// An account's localpart.
///
/// A letter and an index of up to three digits fit inline.
type Localpart = SmallString<[u8; 8]>;

/// A reader's access token.
///
/// Its 42 bytes, the reader's index included, fit inline.
type Token = SmallString<[u8; 48]>;

/// A receipt's request path under the client API.
///
/// The route, a room id and an event id fit inline.
type ReceiptPath = SmallString<[u8; 128]>;

struct Fixture<'a> {
	services: &'a Arc<Services>,
	base: &'a str,
	room_id: OwnedRoomId,
	creator: OwnedUserId,
	root: OwnedEventId,

	/// The thread's replies, oldest first.
	replies: Vec<Reply>,

	/// The plain accounts that read the room past every reply.
	walkers: Vec<OwnedUserId>,

	/// The plain account standing for the unread members.
	unread: OwnedUserId,
}

/// One reply of the thread.
///
/// Its count orders it among the others: the oldest replies are the targets,
/// and a target's later replies are those with greater counts.
struct Reply {
	event_id: OwnedEventId,
	count: u64,
}

/// One reply's redaction and the read receipt posted beside it.
///
/// The redaction's count tells its own permit from the others; its clock
/// starts once it holds the room's state lock.
struct Removed {
	count: u64,
	started: Instant,
	returned: Instant,

	/// The receipt's request, from sending to its answer.
	receipt: Duration,
}

#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn thread_redaction(services: &Arc<Services>, base: &str) -> Result<String> {
	let fixture = Fixture::build(services, base).await?;
	let targets = fixture.replies.get(..TARGETS).unwrap_or_default();
	let newest = targets.iter().max_by_key(|target| target.count);
	let fewest_later = newest.map(|newest| later_replies(&fixture.replies, newest));

	if fewest_later.is_none_or(|later| later < FEWEST_LATER) {
		return Err!("A target has fewer than {FEWEST_LATER} later replies.");
	}

	let opening = fixture
		.replies
		.last()
		.map(|reply| reply.event_id.clone())
		.expect("the thread has replies");

	// The fixture's effects drain first, so the backlog after the load is its own.
	observe_backlog(services).await?;

	let newest = newest.map_or(u64::MAX, |newest| newest.count);

	if !walkers_read(&fixture, newest).await {
		return Err!("A walker has not read the room past every target, or has read the thread.");
	}

	let threads_before: Vec<_> = thread_counts(&fixture).collect().await;
	let holds = observe_holds(services);
	let before = read_counts(services)?;
	let started = Instant::now();
	let removed = redact_all(&fixture, targets, opening).await?;
	let backlog = observe_backlog(services).await?;
	let after = read_counts(services)?;

	if !redacted(services, targets.iter().map(|target| &*target.event_id)).await? {
		return Err!("A reply the load redacted is not stored redacted.");
	}

	if !fell_by_targets(&threads_before, thread_counts(&fixture)).await {
		return Err!("A thread count did not fall by one per target.");
	}

	let redactions = removed.len();
	let last_return = removed.last().map(|removed| removed.returned);
	let window = window(started, last_return);
	let counts: BTreeSet<u64> = removed
		.iter()
		.map(|removed| removed.count)
		.collect();

	let (own, other) = split_holds_by_id(&holds, &counts);
	let outside = process_results(
		removed
			.iter()
			.map(|removed| outside_hold(&own, removed)),
		|samples| latency_fields("outside_hold", samples),
	)?;

	let appends = removed
		.iter()
		.map(|removed| between(removed.started, removed.returned));

	let obligations = obligation_fields(services).await?;
	let report = [
		format!("walkers={WALKERS}"),
		throughput_fields(redactions, window),
		latency_max_fields("redaction", appends),
		latency_max_fields("permit", own.into_values()),
		latency_fields("other_permit", other),
		outside,
		latency_max_fields("receipt", removed.iter().map(|removed| removed.receipt)),
		backlog_fields(last_return, &backlog),
		growth_fields(&before, &after, redactions),
		obligations,
		peak_rss_field()?,
	]
	.join(" ");

	Ok(report)
}

impl<'a> Fixture<'a> {
	/// Builds the room, its members and the thread before the clock starts.
	///
	/// The creator makes the room; the plain accounts join, then the readers,
	/// each group in the order its accounts become ready. After the thread the
	/// walkers read the room, as a main-timeline receipt does.
	#[tracing::instrument(level = "debug", skip_all)]
	async fn build(services: &'a Arc<Services>, base: &'a str) -> Result<Self> {
		let creator = create_user(services, "creator").await?;
		let room_id = create_room(services, &creator).await?;
		let account = async |index: usize| create_user(services, &account_localpart(index)).await;

		let reader = async |index: usize| {
			let localpart: Localpart = format_small_string(format_args!("r{index:02}"));

			register(services, &localpart, &reader_token(index)).await
		};

		let accounts = (0..ACCOUNTS).try_stream().broad_and_then(account);
		let readers = (0..READERS).try_stream().broad_and_then(reader);

		accounts
			.chain(readers)
			.try_for_each(|user| join_room(services, &room_id, [user]))
			.await?;

		let root = RoomMessageEventContent::text_plain("root");
		let root =
			append_event(services, &room_id, &creator, PduBuilder::timeline(&root)).await?;

		let keep = |appended: &Appended, count| Reply {
			event_id: appended.event_id.clone(),
			count,
		};

		let thread = Replies {
			room_id: &room_id,
			author: &creator,
			root: &root,
			total: REPLIES,
		};

		let replies = replies(services, thread, keep).await?;
		let walkers: Vec<_> = (0..WALKERS)
			.map(|index| account_id(services, index))
			.try_collect()?;

		let pusher = &services.pusher;

		walkers
			.iter()
			.stream()
			.for_each(|walker| pusher.reset_notification_counts(walker, &room_id))
			.await;

		Ok(Self {
			services,
			base,
			room_id,
			creator,
			root,
			replies,
			walkers,
			unread: account_id(services, UNREAD)?,
		})
	}
}

fn account_localpart(index: usize) -> Localpart {
	format_small_string(format_args!("m{index:03}"))
}

fn account_id(services: &Services, index: usize) -> Result<OwnedUserId> {
	let localpart = account_localpart(index);
	let server_name = services.globals.server_name();

	UserId::parse_with_server_name(localpart.as_str(), server_name).map_err(Into::into)
}

/// Checks that every walker read the room past `newest`, the newest target's
/// count, and holds no stamp for the thread.
///
/// Each redaction then settles a walker's thread count by walking the later
/// replies, on either side of the comparison.
async fn walkers_read(fixture: &Fixture<'_>, newest: u64) -> bool {
	let Fixture { services, room_id, root, walkers, .. } = fixture;
	let pusher = &services.pusher;

	// Only a confirmed absence counts as no thread stamp; another error fails.
	let has_read = async |walker: &OwnedUserId| {
		let read_past = pusher
			.last_notification_read(walker, room_id)
			.map(|read| read.is_ok_and(|read| read > newest));

		let no_thread_stamp = pusher
			.last_thread_notification_read(walker, room_id, root)
			.map(|read| read.is_err_and(|error| error.is_not_found()));

		read_past.and(no_thread_stamp).await
	};

	walkers.iter().stream().all(has_read).await
}

/// Streams the thread's notification count of every walker, then of the
/// unread account.
///
/// The order is the fixture's, so the counts read before and after the load
/// pair by position.
fn thread_counts<'a>(fixture: &'a Fixture<'_>) -> impl Stream<Item = u64> + Send + 'a {
	let Fixture {
		services, room_id, root, walkers, unread, ..
	} = fixture;

	walkers
		.iter()
		.chain(once(unread))
		.stream()
		.wide_then(|user| {
			services
				.pusher
				.thread_notification_counts(user, room_id)
				.map(|counts| {
					counts
						.get(root)
						.map_or(0, |&(notifications, _)| notifications)
				})
		})
}

/// Checks that each thread count fell by exactly one per target.
///
/// A walker's count falls so only when each walk settled within its budget,
/// and the unread account's by its room stamp alone. Both sides stream the
/// fixture's members in order, so they are the same length.
async fn fell_by_targets<After>(before: &[u64], after: After) -> bool
where
	After: Stream<Item = u64>,
{
	let targets = u64::try_from(TARGETS).expect("the targets fit a count");

	after
		.zip(before.iter().stream())
		.ready_all(|(after, before)| before.checked_sub(after) == Some(targets))
		.await
}

/// Builds a reader's access token.
///
/// Each reader's token carries its index; the server requires 32 characters or
/// more.
fn reader_token(index: usize) -> Token {
	format_small_string(format_args!("append-bench-thread-reader-{index:02}-access-token"))
}

/// Counts the thread's replies appended after `target`.
///
/// Counts order the replies, so the newest target has the fewest later replies
/// and bounds every other target's.
fn later_replies(replies: &[Reply], target: &Reply) -> usize {
	replies
		.iter()
		.filter(|reply| reply.count > target.count)
		.count()
}

/// Redacts each target in turn beside its reader's receipt for the room's
/// latest event.
///
/// The first receipt reads `opening`; each later one reads the redaction before
/// it.
#[tracing::instrument(level = "debug", skip_all)]
async fn redact_all(
	fixture: &Fixture<'_>,
	targets: &[Reply],
	opening: OwnedEventId,
) -> Result<Vec<Removed>> {
	try_unfold((0, opening), async |(index, latest)| {
		let Some(target) = targets.get(index) else {
			return Ok(None);
		};

		let (removed, latest) = redact_one(fixture, index, &target.event_id, &latest).await?;

		Ok(Some((removed, (index.saturating_add(1), latest))))
	})
	.try_collect()
	.await
}

/// Redacts `target` while the reader at `index` posts a receipt for `latest`,
/// and returns the redaction's record beside its event.
///
/// The redaction runs as a task of its own, so this task polls the receipt's
/// request while it runs.
#[tracing::instrument(level = "trace", skip_all)]
async fn redact_one(
	fixture: &Fixture<'_>,
	index: usize,
	target: &EventId,
	latest: &EventId,
) -> Result<(Removed, OwnedEventId)> {
	let Fixture { services, base, room_id, creator, .. } = fixture;
	let task = redact(Arc::clone(services), room_id.clone(), creator.clone(), target.to_owned());
	let redacting = spawn_all(services, once(task));
	let token = reader_token(index);
	let reader = Client { services, base, token: &token };
	let path: ReceiptPath =
		format_small_string(format_args!("rooms/{room_id}/receipt/m.read/{latest}"));

	let receipt = async {
		let sent = Instant::now();

		reader
			.post(&path, &json!({}))
			.map_ok(|_| sent.elapsed())
			.await
	};

	let appended = join_one(redacting);
	let (Appended { event_id, started, returned, .. }, receipt) =
		try_join(appended, receipt).await?;

	let count = services
		.timeline
		.get_pdu_count(&event_id)
		.map_ok(PduCount::into_unsigned)
		.await?;

	let removed = Removed { count, started, returned, receipt };

	Ok((removed, event_id))
}

/// Appends the creator's redaction of `target`.
///
/// As every timed append, its clock starts once it holds the room's state lock.
#[tracing::instrument(level = "trace", skip_all)]
async fn redact(
	services: Arc<Services>,
	room_id: OwnedRoomId,
	creator: OwnedUserId,
	target: OwnedEventId,
) -> Result<Appended> {
	timed_append(&services, &room_id, &creator, redaction(target)).await
}

/// Times a redaction's append outside its own count's hold: the work before
/// its count is taken, and after its permit retires.
///
/// A redaction whose permit was not timed fails the run.
fn outside_hold(own: &OwnHolds, removed: &Removed) -> Result<Duration> {
	own.get(&removed.count)
		.map(|held| between(removed.started, removed.returned).saturating_sub(*held))
		.ok_or_else(|| err!("No permit was timed for the redaction at {}.", removed.count))
}
