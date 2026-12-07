//! Sixty-four senders start together and append events to rooms of their own.
//!
//! Each sender owns four public rooms, which three shared members also join.
//! Each sender cycles through its four rooms, so appends to distinct rooms,
//! under distinct event ids, run at once. Beside the load, a user alone in an
//! unrelated room runs incremental syncs.

use std::{collections::BTreeSet, sync::Arc, time::Instant};

use futures::{TryStreamExt, future::join};
use tokio::sync::{Barrier, watch::channel};
use tuwunel_core::{
	Result,
	arrayvec::ArrayVec,
	itertools::Itertools,
	ruma::{
		OwnedRoomId, OwnedUserId, RoomId, UserId, events::room::message::RoomMessageEventContent,
	},
	utils::stream::{IterStream, TryBroadbandExt},
};
use tuwunel_matrix::pdu::PduBuilder;
use tuwunel_service::Services;

use crate::{
	measure::{
		backlog_fields, growth_fields, latency_fields, obligation_fields, observe_holds,
		peak_rss_field, read_counts, split_holds, throughput_fields, window,
	},
	observe::{drain_after, opening_since, sync_latencies},
	room::{Appended, create_room, create_user, join_room, quiet_client, timed_append},
	spawn_all,
};

const SENDERS: usize = 64;

const ROOMS_PER_SENDER: usize = 4;

const LISTENERS: usize = 3;

const BASE_ROUNDS: usize = 32;

type Listeners = ArrayVec<OwnedUserId, LISTENERS>;

type Rooms = ArrayVec<OwnedRoomId, ROOMS_PER_SENDER>;

/// A sender comes with the rooms it owns.
type Owner = (OwnedUserId, Rooms);

/// Every sender sends the same message in a given round.
type Contents = Arc<[RoomMessageEventContent]>;

struct Sent {
	count: u64,
	started: Instant,
	returned: Instant,
}

#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn many_rooms(
	services: &Arc<Services>,
	base: &str,
	scale: usize,
) -> Result<String> {
	let listeners: Listeners = (0..LISTENERS)
		.try_stream()
		.and_then(async |index| create_user(services, &format!("l{index}")).await)
		.try_collect()
		.await?;

	let owners: Vec<Owner> = (0..SENDERS)
		.try_stream()
		.broad_and_then(async |index| own_rooms(services, index, &listeners).await)
		.try_collect()
		.await?;

	let contents: Contents = (0..BASE_ROUNDS.saturating_mul(scale))
		.map(|round| RoomMessageEventContent::text_plain(format!("round {round}")))
		.collect();

	let quiet = quiet_client(services, base).await?;
	let since = opening_since(&quiet).await?;
	let start = Arc::new(Barrier::new(SENDERS));
	let (finish, finished) = channel(false);
	let holds = observe_holds(services);
	let before = read_counts(services)?;
	let started = Instant::now();
	let senders = spawn_all(
		services,
		owners.into_iter().map(|(sender, rooms)| {
			send(Arc::clone(services), sender, rooms, contents.clone(), Arc::clone(&start))
		}),
	);

	let load = async {
		let sent = senders
			.join_all()
			.await
			.into_iter()
			.collect::<Result<Vec<_>>>();

		finish.send_replace(true);
		drain_after(services, sent).await
	};

	let (loaded, syncs) = join(load, sync_latencies(&quiet, since, &finished)).await;
	let ((sent, backlog), syncs) = (loaded?, syncs?);
	let after = read_counts(services)?;
	let events: usize = sent.iter().map(Vec::len).sum();
	let last_return = sent
		.iter()
		.flatten()
		.map(|sent| sent.returned)
		.max();

	let window = window(started, last_return);

	let counts: BTreeSet<u64> = sent
		.iter()
		.flatten()
		.map(|sent| sent.count)
		.collect();

	let (own, other) = split_holds(&holds, &counts);
	let append_latencies = sent.iter().flatten().map(|sent| {
		sent.returned
			.saturating_duration_since(sent.started)
	});

	let obligations = obligation_fields(services).await?;
	let report = format!(
		"scale={scale} {} {} {} {} {} {} {} {} {}",
		throughput_fields(events, window),
		latency_fields("append", append_latencies),
		latency_fields("permit", own),
		latency_fields("other_permit", other),
		latency_fields("sync", syncs),
		backlog_fields(last_return, &backlog),
		growth_fields(&before, &after, events),
		obligations,
		peak_rss_field()?,
	);

	Ok(report)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn own_rooms(
	services: &Services,
	index: usize,
	listeners: &[OwnedUserId],
) -> Result<Owner> {
	let sender = create_user(services, &format!("s{index:02}")).await?;
	let rooms = (0..ROOMS_PER_SENDER)
		.try_stream()
		.and_then(async |_| {
			let room_id = create_room(services, &sender).await?;

			join_room(services, &room_id, listeners).await?;

			Ok(room_id)
		})
		.try_collect()
		.await?;

	Ok((sender, rooms))
}

/// Sends this sender's rounds, each over its rooms in turn.
///
/// Every sender waits at the barrier for its peers before its first append,
/// so the burst starts together.
#[tracing::instrument(level = "debug", skip_all)]
async fn send(
	services: Arc<Services>,
	sender: OwnedUserId,
	rooms: Rooms,
	contents: Contents,
	start: Arc<Barrier>,
) -> Result<Vec<Sent>> {
	start.wait().await;

	contents
		.iter()
		.cartesian_product(&rooms)
		.try_stream()
		.and_then(async |(content, room_id)| send_one(&services, &sender, room_id, content).await)
		.try_collect()
		.await
}

#[tracing::instrument(level = "trace", skip_all)]
async fn send_one(
	services: &Services,
	sender: &UserId,
	room_id: &RoomId,
	content: &RoomMessageEventContent,
) -> Result<Sent> {
	let Appended { event_id, started, returned, .. } =
		timed_append(services, room_id, sender, PduBuilder::timeline(content)).await?;

	let count = services
		.timeline
		.get_pdu_id(&event_id)
		.await?
		.pdu_count()
		.into_unsigned();

	Ok(Sent { count, started, returned })
}
