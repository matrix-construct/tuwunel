//! Appends thousands of replies to one thread root, one after another.
//!
//! The room has four members. Each reply names the root and the reply before
//! it, so every append extends the same thread; the first and last replies are
//! reported apart, showing how the cost moves as the thread grows.

use std::{
	collections::BTreeSet,
	sync::Arc,
	time::{Duration, Instant},
};

use futures::{TryStreamExt, stream::try_unfold};
use tuwunel_core::{
	Result,
	arrayvec::ArrayVec,
	ruma::{
		EventId, OwnedEventId, OwnedUserId, RoomId, UserId,
		events::{
			relation::Thread,
			room::message::{Relation, RoomMessageEventContent},
		},
	},
	utils::stream::IterStream,
};
use tuwunel_matrix::pdu::PduBuilder;
use tuwunel_service::Services;

use crate::{
	measure::{
		backlog_fields, between, growth_fields, latency_fields, obligation_fields, observe_holds,
		peak_rss_field, read_counts, split_holds, throughput_fields, window,
	},
	observe::observe_backlog,
	room::{Appended, append_event, create_room, create_user, join_room, timed_append},
};

const MEMBERS: usize = 4;

/// The members' accounts take these names; the first starts the thread.
const NAMES: [&str; MEMBERS] = ["t0", "t1", "t2", "t3"];

const REPLIES: usize = 2048;

/// The first and the last this many replies are reported apart.
const EDGE: usize = 256;

type Members = ArrayVec<OwnedUserId, MEMBERS>;

struct Reply {
	count: u64,
	started: Instant,
	returned: Instant,
}

/// The thread a reply loop extends, and how many replies it appends.
///
/// `total` counts the replies the loop appends; the root is not among them.
pub(crate) struct Replies<'a> {
	pub(crate) room_id: &'a RoomId,
	pub(crate) author: &'a UserId,
	pub(crate) root: &'a EventId,
	pub(crate) total: usize,
}

#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn large_thread(services: &Arc<Services>) -> Result<String> {
	let members: Members = NAMES
		.into_iter()
		.try_stream()
		.and_then(|name| create_user(services, name))
		.try_collect()
		.await?;

	let (author, others) = members
		.split_first()
		.expect("the room has members");

	let room_id = create_room(services, author).await?;

	join_room(services, &room_id, others).await?;

	let root = RoomMessageEventContent::text_plain("root");
	let root = append_event(services, &room_id, author, PduBuilder::timeline(&root)).await?;
	let thread = Replies {
		room_id: &room_id,
		author,
		root: &root,
		total: REPLIES,
	};

	let keep = |appended: &Appended, count| Reply {
		count,
		started: appended.started,
		returned: appended.returned,
	};

	let holds = observe_holds(services);
	let before = read_counts(services)?;
	let started = Instant::now();
	let replies = replies(services, thread, keep).await?;
	let backlog = observe_backlog(services).await?;
	let after = read_counts(services)?;
	let last_return = replies.last().map(|last| last.returned);
	let window = window(started, last_return);

	let counts: BTreeSet<u64> = replies.iter().map(|reply| reply.count).collect();
	let (own, other) = split_holds(&holds, &counts);
	let (first, rest) = replies.split_at(EDGE.min(replies.len()));
	let last = rest
		.get(rest.len().saturating_sub(EDGE)..)
		.unwrap_or_default();

	let obligations = obligation_fields(services).await?;
	let report = [
		throughput_fields(replies.len(), window),
		latency_fields("reply", latencies(&replies)),
		latency_fields("first_replies", latencies(first)),
		latency_fields("last_replies", latencies(last)),
		latency_fields("permit", own),
		latency_fields("other_permit", other),
		backlog_fields(last_return, &backlog),
		growth_fields(&before, &after, replies.len()),
		obligations,
		peak_rss_field()?,
	]
	.join(" ");

	Ok(report)
}

/// Appends `total` replies to `root`'s thread in turn, each following the one
/// before, and collects what `keep` makes of each.
///
/// `keep` sees the reply's timed append and its count. A reply's time ends as
/// its append returns, before its count is looked up.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn replies<Keep, Kept>(
	services: &Services,
	Replies { room_id, author, root, total }: Replies<'_>,
	keep: Keep,
) -> Result<Vec<Kept>>
where
	Keep: Fn(&Appended, u64) -> Kept + Send + Sync,
	Kept: Send,
{
	try_unfold((0, root.to_owned()), async |(index, latest)| {
		if index == total {
			return Ok(None);
		}

		let content = reply(index, root.to_owned(), latest);
		let appended =
			timed_append(services, room_id, author, PduBuilder::timeline(&content)).await?;

		let count = services
			.timeline
			.get_pdu_id(&appended.event_id)
			.await?
			.pdu_count()
			.into_unsigned();

		let kept = keep(&appended, count);

		Ok(Some((kept, (index.saturating_add(1), appended.event_id))))
	})
	.try_collect()
	.await
}

/// Builds a reply in `root`'s thread that follows `latest`.
///
/// `root` names the thread; `latest`, the reply before, is the in-reply-to
/// fallback for clients without threads.
fn reply(index: usize, root: OwnedEventId, latest: OwnedEventId) -> RoomMessageEventContent {
	let mut content = RoomMessageEventContent::text_plain(format!("reply {index}")); // non-exhaustive type

	content.relates_to = Some(Relation::Thread(Thread::plain(root, latest)));
	content
}

fn latencies(replies: &[Reply]) -> impl Iterator<Item = Duration> + '_ {
	replies
		.iter()
		.map(|reply| between(reply.started, reply.returned))
}
