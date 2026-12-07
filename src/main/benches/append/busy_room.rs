//! Sixteen local senders append concurrently to one busy room.
//!
//! A public room holds a thousand local members, an appservice's user and a
//! receipt reader among them, and one remote member. Sixteen members, each with
//! a pusher pointing at a loopback sink, send at once, each its events in turn,
//! alternating text, which notifies every other member and so pushes to the
//! other fifteen senders, and notices, which notify none. Beside the load the
//! reader posts read receipts, and two observers wait for each event to become
//! searchable and to be queued for the remote server; the appservice and the
//! pushers are timed at their sinks. Once the load ends, a third observer waits
//! for the obligation backlog, if the server keeps one, to drain. An append's
//! clock starts once it holds the room's state lock; the wait for the lock is
//! reported apart.

use std::{
	collections::BTreeSet,
	pin::pin,
	sync::Arc,
	time::{Duration, Instant},
};

use futures::{
	StreamExt, TryStreamExt,
	channel::mpsc::{UnboundedSender, unbounded},
	future::join4,
};
use serde_json::json;
use tokio::sync::watch::{self, channel};
use tuwunel_core::{
	Err, Result, err,
	itertools::Itertools,
	result::NotFound,
	ruma::{
		OwnedEventId, OwnedRoomId, OwnedUserId, RoomId, UserId,
		api::client::{
			push::{
				Pusher, PusherIds, PusherInit, PusherKind,
				set_pusher::v3::{PusherAction, Request as SetPusherRequest},
			},
			search::search_events::v3::Criteria,
		},
		device_id,
		events::room::message::RoomMessageEventContent,
		push::{HttpPusherData, PushFormat},
	},
	utils::stream::{IterStream, TryBroadbandExt, TryReadyExt, TryWidebandExt},
};
use tuwunel_matrix::pdu::{PduBuilder, RawPduId};
use tuwunel_service::{Services, rooms::search::RoomQuery};

use crate::{
	client::{Client, register},
	measure::{
		Holds, backlog_fields, growth_fields, latency_fields, micros_after, obligation_fields,
		observe_holds, peak_rss_field, read_counts, split_holds, throughput_fields, window,
	},
	observe::{
		Backlog, Completions, EventIds, Sink, completions, drain_after, receipt_latencies,
		serve_sink,
	},
	room::{Appended, append_event, create_room, create_user, join_room, timed_append},
	spawn_all,
	stub::{Stub, register as register_stub},
};

/// The fixture's own accounts; with the appservice's user and the receipt
/// reader they make the room's thousand local members.
const MEMBERS: usize = 998;

/// The senders own the pushers, so each text is pushed to the other senders.
const SENDERS: usize = 16;

const PUSHED: usize = SENDERS - 1;

const BASE_PER_SENDER: usize = 128;

/// The remote member's server, which each local event is queued for.
const REMOTE: &str = "remote.invalid";

/// The receipt reader's access token; the server requires 32 characters or
/// more.
const READER_TOKEN: &str = "append-bench-receipt-reader-access-token";

type CompletionSender = UnboundedSender<Arc<Sent>>;

/// A sender returns its events in the order it appended them.
type Batch = Vec<Arc<Sent>>;

/// An observer pairs each event with when it saw the event's effect.
type Observation = (Arc<Sent>, Instant);

/// One event a sender appended, as the observers and the report read it.
struct Sent {
	event_id: OwnedEventId,
	pdu_id: RawPduId,
	text: bool,

	/// The search for the word only this event's body holds.
	criteria: Criteria,

	/// The event's row in the remote server's sending queue.
	queue_key: Vec<u8>,

	/// When the append asked for the room's state lock.
	asked: Instant,

	/// When the append held the lock, which starts its clock.
	started: Instant,

	returned: Instant,
}

/// Where a sender hands each event it appended.
#[derive(Clone)]
struct Publish {
	searches: CompletionSender,
	queues: CompletionSender,
	latest: watch::Sender<OwnedEventId>,
}

struct Fixture<'a> {
	room_id: OwnedRoomId,

	/// The fixture's accounts in creation order: the creator, the sixteen
	/// senders, who own the pushers, then the rest.
	members: Vec<OwnedUserId>,

	reader: Client<'a>,
	appservice: Sink,
	pushes: Sink,

	/// The last event before the load, which the first receipt reads.
	opening: OwnedEventId,
}

struct Report<'a> {
	started: Instant,
	sent: &'a [Arc<Sent>],
	searched: &'a [Observation],
	queued: &'a [Observation],
	transacted: &'a Completions<'a>,
	pushed: &'a Completions<'a>,
	receipts: &'a [Duration],
	holds: &'a Holds,

	backlog: &'a Backlog,
}

#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn busy_room(
	services: &Arc<Services>,
	base: &str,
	scale: usize,
) -> Result<String> {
	let Fixture {
		room_id,
		members,
		reader,
		appservice,
		pushes,
		opening,
	} = Fixture::build(services, base).await?;

	let (searches, searched) = unbounded();
	let (queues, queued) = unbounded();
	let (latest, latest_seen) = channel(opening);
	let (finish, finished) = channel(false);
	let publish = Publish { searches, queues, latest };
	let holds = observe_holds(services);
	let before = read_counts(services)?;
	let per_sender = BASE_PER_SENDER.saturating_mul(scale);
	let started = Instant::now();
	let senders = spawn_all(
		services,
		members
			.into_iter()
			.skip(1)
			.take(SENDERS)
			.map(|sender| {
				send(Arc::clone(services), room_id.clone(), sender, per_sender, publish.clone())
			}),
	);

	drop(publish);

	let load = async {
		let sent = senders
			.join_all()
			.await
			.into_iter()
			.flatten_ok()
			.collect::<Result<Vec<_>>>();

		finish.send_replace(true);
		drain_after(services, sent).await
	};

	let searched = completions(searched, async |sent: &Arc<Sent>| {
		searchable(services, &room_id, &sent.criteria).await
	});

	let queued =
		completions(queued, async |sent: &Arc<Sent>| queued_for_remote(services, sent).await);

	let receipts = receipt_latencies(&reader, &room_id, &latest_seen, &finished);
	let (loaded, searched, queued, receipts) = join4(load, searched, queued, receipts).await;
	let ((sent, backlog), searched, queued, receipts) = (loaded?, searched?, queued?, receipts?);
	let all: EventIds<'_> = sent.iter().map(|sent| &*sent.event_id).collect();

	let texts: EventIds<'_> = sent
		.iter()
		.filter(|sent| sent.text)
		.map(|sent| &*sent.event_id)
		.collect();

	let transacted = appservice.settle(&all, 1).await?;
	let pushed = pushes.settle(&texts, PUSHED).await?;
	let after = read_counts(services)?;
	let line = line(&Report {
		started,
		sent: &sent,
		searched: &searched,
		queued: &queued,
		transacted: &transacted,
		pushed: &pushed,
		receipts: &receipts,
		holds: &holds,
		backlog: &backlog,
	})?;

	let growth = growth_fields(&before, &after, sent.len());
	let obligations = obligation_fields(services).await?;
	let rss = peak_rss_field()?;

	Ok(format!("scale={scale} {line} {growth} {obligations} {rss}"))
}

/// Appends `events` events from one sender in turn.
///
/// Each event goes to the observers as its append returns.
#[tracing::instrument(level = "debug", skip_all)]
async fn send(
	services: Arc<Services>,
	room_id: OwnedRoomId,
	sender: OwnedUserId,
	events: usize,
	publish: Publish,
) -> Result<Batch> {
	(0..events)
		.try_stream()
		.and_then(|index| send_one(&services, &room_id, &sender, index, &publish))
		.try_collect()
		.await
}

#[tracing::instrument(level = "trace", skip_all)]
async fn send_one(
	services: &Services,
	room_id: &RoomId,
	sender: &UserId,
	index: usize,
	publish: &Publish,
) -> Result<Arc<Sent>> {
	let text = index.is_multiple_of(2);
	let token = format!("{}x{index}", sender.localpart());
	let body = format!("bench {token}");
	let content = if text {
		RoomMessageEventContent::text_plain(body)
	} else {
		RoomMessageEventContent::notice_plain(body)
	};

	let Appended { event_id, asked, started, returned } =
		timed_append(services, room_id, sender, PduBuilder::timeline(&content)).await?;

	let pdu_id = services.timeline.get_pdu_id(&event_id).await?;
	let queue_key = [REMOTE.as_bytes(), &[0xFF], pdu_id.as_ref()].concat();
	let sent = Arc::new(Sent {
		event_id,
		pdu_id,
		text,
		criteria: Criteria::new(token),
		queue_key,
		asked,
		started,
		returned,
	});

	publish
		.searches
		.unbounded_send(sent.clone())
		.map_err(|_| err!("The search observer stopped."))?;

	publish
		.queues
		.unbounded_send(sent.clone())
		.map_err(|_| err!("The federation queue observer stopped."))?;

	publish.latest.send_replace(sent.event_id.clone());

	Ok(sent)
}

#[tracing::instrument(level = "trace", skip_all)]
async fn searchable(services: &Services, room_id: &RoomId, criteria: &Criteria) -> Result<bool> {
	let query = RoomQuery {
		room_id,
		user_id: None,
		criteria,
		limit: 1,
		before: None,
	};

	let hits = services.search.search_pdu_ids(&query).await?;

	Ok(pin!(hits).next().await.is_some())
}

#[tracing::instrument(level = "trace", skip_all)]
async fn queued_for_remote(services: &Services, sent: &Sent) -> Result<bool> {
	services.db["servernameevent_data"]
		.exists(&sent.queue_key)
		.await
		.optional()
		.map(|found| found.is_some())
}

impl<'a> Fixture<'a> {
	#[tracing::instrument(level = "debug", skip_all)]
	async fn build(services: &'a Services, base: &'a str) -> Result<Self> {
		let members: Vec<OwnedUserId> = (0..MEMBERS)
			.try_stream()
			.wide_and_then(async |index| create_user(services, &format!("m{index:04}")).await)
			.try_collect()
			.await?;

		let (creator, others) = members
			.split_first()
			.expect("the room has members");

		let room_id = create_room(services, creator).await?;
		let peer = UserId::parse(format!("@peer:{REMOTE}"))?;
		let bridge = create_user(services, "bench_bridge_member").await?;

		join_room(services, &room_id, others).await?;
		join_room(services, &room_id, [&peer, &bridge]).await?;

		let appservice = serve_sink(services).await?;
		let stub = Stub {
			id: "bench",
			url: &appservice.url,
			sender_localpart: "bench_bridge",
			users: "@bench_bridge_.*",
			msc3202: false,
		};

		register_stub(services, &stub).await?;

		let pushes = serve_sink(services).await?;
		let notify = format!("{}/_matrix/push/v1/notify", pushes.url);

		others
			.iter()
			.take(SENDERS)
			.try_stream()
			.broad_and_then(|user| set_pusher(services, user, &notify))
			.ready_try_for_each(Ok)
			.await?;

		register(services, "reader", READER_TOKEN).await?;

		let reader = Client { services, base, token: READER_TOKEN };

		reader
			.post(&format!("rooms/{room_id}/join"), &json!({}))
			.await?;

		let opening = RoomMessageEventContent::text_plain("opening");
		let opening =
			append_event(services, &room_id, creator, PduBuilder::timeline(&opening)).await?;

		Ok(Self {
			room_id,
			members,
			reader,
			appservice,
			pushes,
			opening,
		})
	}
}

/// Points one member's HTTP pusher at the push sink.
#[tracing::instrument(level = "debug", skip_all)]
async fn set_pusher(services: &Services, user: &UserId, notify: &str) -> Result {
	let display_name = || "Append bench".into();
	let pusher: Pusher = PusherInit {
		ids: PusherIds::new(user.localpart().to_owned(), "org.tuwunel.bench".to_owned()),
		kind: PusherKind::Http(event_ids_only(notify)),
		app_display_name: display_name(),
		device_display_name: display_name(),
		profile_tag: None,
		lang: "en".into(),
	}
	.into();

	let action: PusherAction = SetPusherRequest::post(pusher).action;

	services
		.pusher
		.set_pusher(user, device_id!("APPENDBENCH"), &action)
		.await
}

fn event_ids_only(notify: &str) -> HttpPusherData {
	let mut data = HttpPusherData::new(notify.to_owned()); // non-exhaustive type
	data.format = Some(PushFormat::EventIdOnly);
	data
}

fn line(report: &Report<'_>) -> Result<String> {
	let latency = |sent: &Arc<Sent>| {
		sent.returned
			.saturating_duration_since(sent.started)
	};

	let last_return = report.sent.iter().map(|sent| sent.returned).max();
	let window = window(report.started, last_return);

	let drains = drain_fields(report, last_return)?;
	let counts: BTreeSet<u64> = report
		.sent
		.iter()
		.map(|sent| sent.pdu_id.pdu_count().into_unsigned())
		.collect();

	let (own, other) = split_holds(report.holds, &counts);
	let appends = |text: bool| {
		report
			.sent
			.iter()
			.filter(move |sent| sent.text == text)
			.map(latency)
	};

	let lock_waits = report
		.sent
		.iter()
		.map(|sent| sent.started.saturating_duration_since(sent.asked));

	let fields = [
		throughput_fields(report.sent.len(), window),
		latency_fields("text", appends(true)),
		latency_fields("notice", appends(false)),
		latency_fields("lock", lock_waits),
		latency_fields("search", observed(report.searched)),
		latency_fields("queue", observed(report.queued)),
		latency_fields("appservice", since_start(report.sent, report.transacted)),
		latency_fields("push", since_start(report.sent, report.pushed)),
		drains,
		latency_fields("permit", own),
		latency_fields("other_permit", other),
		latency_fields("receipt", report.receipts.iter().copied()),
	];

	Ok(fields.join(" "))
}

/// Formats the drain, from the last append's return to the last effect seen,
/// beside each effect's own and the obligation backlog's.
///
/// The drain is the latest of the four effects' drains; a run where it is not
/// fails.
fn drain_fields(report: &Report<'_>, last_return: Option<Instant>) -> Result<String> {
	let effects = observed_at(report.searched)
		.chain(observed_at(report.queued))
		.chain(report.transacted.values().copied())
		.chain(report.pushed.values().copied());

	let drain = micros_after(last_return, effects);
	let search = micros_after(last_return, observed_at(report.searched));
	let queue = micros_after(last_return, observed_at(report.queued));
	let appservice = micros_after(last_return, report.transacted.values().copied());
	let push = micros_after(last_return, report.pushed.values().copied());
	let latest = [search, queue, appservice, push]
		.into_iter()
		.max()
		.unwrap_or_default();

	if latest != drain {
		return Err!("The effects' drains peak at {latest} us, but the drain is {drain} us.");
	}

	let backlog = backlog_fields(last_return, report.backlog);
	let fields = format!(
		"drain_us={drain} drain_search_us={search} drain_queue_us={queue} \
		 drain_appservice_us={appservice} drain_push_us={push} {backlog}"
	);

	Ok(fields)
}

/// Times each observed effect from its event's append starting, the lock held.
fn observed(completions: &[Observation]) -> impl Iterator<Item = Duration> + '_ {
	completions
		.iter()
		.map(|(sent, at)| at.saturating_duration_since(sent.started))
}

fn observed_at(completions: &[Observation]) -> impl Iterator<Item = Instant> + '_ {
	completions.iter().map(|(_, at)| *at)
}

/// Times each completed delivery from its event's append starting, the lock
/// held.
///
/// An event with no delivery, a notice at the push sink, is left out.
fn since_start<'a>(
	sent: &'a [Arc<Sent>],
	completions: &'a Completions<'_>,
) -> impl Iterator<Item = Duration> + 'a {
	sent.iter().filter_map(|sent| {
		completions
			.get(&*sent.event_id)
			.map(|completed| completed.saturating_duration_since(sent.started))
	})
}
