//! Sixty-four owners start together, each removing the reactions in its room.
//!
//! Each owner's public room has three shared members besides it. Before the
//! load each owner sends one message there and 32 reactions to it; the load
//! redacts every reaction, each owner its own in order. Beside the load, a
//! prober waits 5 ms before each append of a text to a room of its own, and an
//! observer times each text until it is searchable. After the owners finish,
//! the load waits for the obligation backlog, if the server keeps one, to
//! drain. A redaction's clock starts once it holds the room's state lock; the
//! wait for the lock is reported apart. The store's counts are per append, the
//! prober's included.

use std::{
	collections::BTreeSet,
	iter::once,
	sync::Arc,
	time::{Duration, Instant},
};

use futures::{
	FutureExt, TryStreamExt,
	channel::mpsc::{UnboundedSender, unbounded},
	future::join3,
	stream::try_unfold,
};
use tokio::{
	sync::{
		Barrier,
		watch::{Receiver, channel},
	},
	time::sleep,
};
use tuwunel_core::{
	Err, Result,
	arrayvec::ArrayVec,
	err,
	ruma::{
		OwnedEventId, OwnedRoomId, OwnedUserId, RoomId, UserId,
		api::client::search::search_events::v3::Criteria,
		events::{
			reaction::ReactionEventContent,
			relation::Annotation,
			room::{message::RoomMessageEventContent, redaction::RoomRedactionEventContent},
		},
	},
	utils::stream::{IterStream, TryBroadbandExt, TryReadyExt},
};
use tuwunel_matrix::pdu::PduBuilder;
use tuwunel_service::Services;

use crate::{
	measure::{
		backlog_fields, growth_fields, latency_fields, latency_max_fields, obligation_fields,
		observe_holds, peak_rss_field, read_counts, split_holds, throughput_fields, window,
	},
	observe::{completions, drain_after, observe_backlog, redacted, searchable},
	room::{Appended, append_event, create_room, create_user, join_room, timed_append},
	spawn_all,
};

const OWNERS: usize = 64;

const LISTENERS: usize = 3;

const REACTIONS: usize = 32;

const PROBE_PAUSE: Duration = Duration::from_millis(5);

type Listeners = ArrayVec<OwnedUserId, LISTENERS>;

/// An owner, its room, and the reactions it sent there.
///
/// The reactions are oldest first, the order the load redacts them in.
struct Owner {
	user_id: OwnedUserId,
	room_id: OwnedRoomId,
	reactions: Vec<OwnedEventId>,
}

/// One reaction's removal, as the report reads it.
///
/// The redaction's count tells its own permit from the others; its instants
/// time the wait for the lock and the append apart.
struct Removed {
	target: OwnedEventId,
	count: u64,

	/// When the redaction asked for the room's state lock.
	asked: Instant,

	/// When the redaction held the lock, which starts its clock.
	started: Instant,

	returned: Instant,
}

/// One text the prober appended, which the search observer waits for.
///
/// Its word is in no other event's body, so a hit is this text.
struct Probe {
	/// The search for the word only this text's body holds.
	criteria: Criteria,

	/// When the append held the lock, which starts the observer's clock.
	started: Instant,
}

#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn reaction_removal(services: &Arc<Services>) -> Result<String> {
	let listeners: Listeners = (0..LISTENERS)
		.try_stream()
		.and_then(async |index| create_user(services, &format!("l{index}")).await)
		.try_collect()
		.await?;

	let owners: Vec<Owner> = (0..OWNERS)
		.try_stream()
		.broad_and_then(async |index| own_room(services, index, &listeners).await)
		.try_collect()
		.await?;

	let prober = create_user(services, "prober").await?;
	let probe_room = create_room(services, &prober).await?;

	join_room(services, &probe_room, &listeners).await?;

	// The fixture's effects drain first, so the probe shares the runner with the removals alone.
	observe_backlog(services).await?;

	let (probes, probed) = unbounded();
	let (finish, finished) = channel(false);
	let start = Arc::new(Barrier::new(OWNERS));
	let holds = observe_holds(services);
	let before = read_counts(services)?;
	let started = Instant::now();
	let removers = spawn_all(
		services,
		owners
			.into_iter()
			.map(|owner| remove(Arc::clone(services), owner, Arc::clone(&start))),
	);

	let probing = probe(Arc::clone(services), probe_room.clone(), prober, finished, probes);
	let probers = spawn_all(services, once(probing));
	let load = async {
		let removed = removers
			.join_all()
			.map(|outcomes| outcomes.into_iter().collect::<Result<Vec<_>>>())
			.await;

		finish.send_replace(true);
		drain_after(services, removed).await
	};

	let probing = probers
		.join_all()
		.map(|probed| probed.into_iter().collect::<Result>());

	let searched = completions(probed, async |probe: &Probe| {
		searchable(services, &probe_room, &probe.criteria).await
	});

	let (loaded, probing, searched) = join3(load, probing, searched).await;
	let ((removed, backlog), searched) = (loaded?, searched?);

	probing?;

	let after = read_counts(services)?;
	let removals = || removed.iter().flatten();

	if searched.is_empty() {
		return Err!("The prober appended no text before the load ended.");
	}

	if !redacted(services, removals().map(|removed| &*removed.target)).await? {
		return Err!("A reaction the load removed is not stored redacted.");
	}

	let events: usize = removed.iter().map(Vec::len).sum();
	let last_return = removals().map(|removed| removed.returned).max();
	let window = window(started, last_return);
	let counts: BTreeSet<u64> = removals().map(|removed| removed.count).collect();
	let (own, other) = split_holds(&holds, &counts);
	let probe_latencies = searched
		.iter()
		.map(|(probe, seen)| seen.saturating_duration_since(probe.started));

	let obligations = obligation_fields(services).await?;
	let report = [
		throughput_fields(events, window),
		latency_fields("redaction", removals().map(latency)),
		latency_fields("lock", removals().map(lock_wait)),
		latency_fields("permit", own),
		latency_fields("other_permit", other),
		latency_max_fields("probe", probe_latencies),
		backlog_fields(last_return, &backlog),
		growth_fields(&before, &after, events.saturating_add(searched.len())),
		obligations,
		peak_rss_field()?,
	]
	.join(" ");

	Ok(report)
}

/// Prepares one owner's room and the reactions the load removes.
///
/// It runs before the clock starts, so the room's setup and the reactions'
/// appends are outside every timed figure.
#[tracing::instrument(level = "debug", skip_all)]
async fn own_room(services: &Services, index: usize, listeners: &[OwnedUserId]) -> Result<Owner> {
	let user_id = create_user(services, &format!("o{index:02}")).await?;
	let room_id = create_room(services, &user_id).await?;

	join_room(services, &room_id, listeners).await?;

	let message = RoomMessageEventContent::text_plain("react to this");
	let message =
		append_event(services, &room_id, &user_id, PduBuilder::timeline(&message)).await?;

	let reactions = (0..REACTIONS)
		.try_stream()
		.and_then(async |key| {
			let annotation = Annotation::new(message.clone(), format!("r{key}"));
			let reaction = ReactionEventContent::new(annotation);

			append_event(services, &room_id, &user_id, PduBuilder::timeline(&reaction)).await
		})
		.try_collect()
		.await?;

	Ok(Owner { user_id, room_id, reactions })
}

/// Redacts this owner's reactions in order.
///
/// Every owner waits at the barrier for its peers before its first redaction,
/// so the removals start together.
#[tracing::instrument(level = "debug", skip_all)]
async fn remove(
	services: Arc<Services>,
	Owner { user_id, room_id, reactions }: Owner,
	start: Arc<Barrier>,
) -> Result<Vec<Removed>> {
	let removed = Vec::with_capacity(reactions.len());

	start.wait().await;

	reactions
		.into_iter()
		.try_stream()
		.and_then(async |target| remove_one(&services, &room_id, &user_id, target).await)
		.ready_try_fold(removed, |mut removed, one| {
			removed.push(one);
			Ok(removed)
		})
		.await
}

#[tracing::instrument(level = "trace", skip_all)]
async fn remove_one(
	services: &Services,
	room_id: &RoomId,
	owner: &UserId,
	target: OwnedEventId,
) -> Result<Removed> {
	let content = RoomRedactionEventContent::new_v11(target.clone());
	let builder = PduBuilder::timeline(&content);
	let builder = PduBuilder { redacts: content.redacts, ..builder };

	let Appended { event_id, asked, started, returned } =
		timed_append(services, room_id, owner, builder).await?;

	let count = services
		.timeline
		.get_pdu_id(&event_id)
		.await?
		.pdu_count()
		.into_unsigned();

	Ok(Removed { target, count, asked, started, returned })
}

/// Appends a text holding a word of its own to the probe room after each
/// `PROBE_PAUSE` until `finished` turns true.
///
/// Each text goes to the search observer as its append returns; the observer's
/// clock for it started when the append held the room's lock.
#[tracing::instrument(level = "debug", skip_all)]
async fn probe(
	services: Arc<Services>,
	room_id: OwnedRoomId,
	prober: OwnedUserId,
	finished: Receiver<bool>,
	probes: UnboundedSender<Probe>,
) -> Result {
	try_unfold(0_usize, async |index| {
		sleep(PROBE_PAUSE).await;

		if *finished.borrow() {
			return Ok(None);
		}

		probe_one(&services, &room_id, &prober, index, &probes).await?;

		Ok(Some(((), index.saturating_add(1))))
	})
	.ready_try_for_each(Ok)
	.await
}

#[tracing::instrument(level = "trace", skip_all)]
async fn probe_one(
	services: &Services,
	room_id: &RoomId,
	prober: &UserId,
	index: usize,
	probes: &UnboundedSender<Probe>,
) -> Result {
	let token = format!("probe{index}");
	let content = RoomMessageEventContent::text_plain(format!("bench {token}"));
	let Appended { started, .. } =
		timed_append(services, room_id, prober, PduBuilder::timeline(&content)).await?;

	probes
		.unbounded_send(Probe { criteria: Criteria::new(token), started })
		.map_err(|_| err!("The search observer stopped."))
}

fn latency(removed: &Removed) -> Duration {
	removed
		.returned
		.saturating_duration_since(removed.started)
}

fn lock_wait(removed: &Removed) -> Duration {
	removed
		.started
		.saturating_duration_since(removed.asked)
}
