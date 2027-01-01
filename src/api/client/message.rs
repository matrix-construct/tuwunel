use axum::extract::State;
use futures::{FutureExt, StreamExt, TryFutureExt, pin_mut};
use ruma::{
	DeviceId, RoomId, UInt, UserId,
	api::{
		Direction,
		client::{filter::RoomEventFilter, message::get_message_events},
	},
	events::{
		AnyStateEvent, StateEventType, TimelineEventType, TimelineEventType::*,
		relation::RelationType,
	},
	serde::Raw,
};
use tuwunel_core::{
	Err, Result, at, err, ref_at,
	smallvec::SmallVec,
	utils::{
		BoolExt, IterStream, OptionExt, ReadyExt,
		future::OptionFutureExt,
		math::usize_from_ruma_bounded,
		result::LogErr,
		stream::{BroadbandExt, TryIgnore, WidebandExt},
	},
	warn,
};
use tuwunel_matrix::{
	PduId,
	event::{Event, Matches},
	pdu::{PduCount, PduEvent, Requester},
};
use tuwunel_service::{
	Services,
	rooms::{
		lazy_loading,
		lazy_loading::{Options, Witness},
		short::ShortRoomId,
		state_accessor::StateView,
		timeline::PdusIterItem,
	},
};

use super::visibility_filter;
use crate::{
	RumaInline,
	utils::{bundled, is_ignored_sender},
};

/// Shared inputs for [`get_messages`], the pagination core behind both the
/// client-server `/messages` route and the admin room-messages endpoint.
pub struct MessagesArgs<'a> {
	/// Room whose timeline is paginated.
	pub room_id: &'a RoomId,

	/// User requesting the timeline page.
	pub sender_user: &'a UserId,

	/// Requesting device used for lazy-loading membership state.
	pub sender_device: Option<&'a DeviceId>,

	/// Optional starting pagination token.
	pub from: Option<&'a str>,

	/// Optional stopping pagination token.
	pub to: Option<&'a str>,

	/// Direction in which to paginate the timeline.
	pub dir: Direction,

	/// Requested maximum number of returned timeline events.
	pub limit: Option<UInt>,

	/// Filter for timeline events and membership state.
	pub filter: &'a RoomEventFilter,

	/// Skip the room-visibility gate and the per-event visibility and ignore
	/// filters, for admin callers that see all history.
	pub bypass_visibility: bool,
}

/// list of safe and common non-state events to ignore if the user is ignored.
/// MUST be sorted by `TimelineEventType::event_type_str()` for `binary_search`.
const IGNORED_MESSAGE_TYPES: &[TimelineEventType] = &[
	CallInvite,           // m.call.invite
	KeyVerificationStart, // m.key.verification.start
	Location,             // m.location
	PollStart,            // m.poll.start
	Reaction,             // m.reaction
	RoomEncrypted,        // m.room.encrypted
	RoomMessage,          // m.room.message
	Sticker,              // m.sticker
	Audio,                // org.matrix.msc1767.audio
	Emote,                // org.matrix.msc1767.emote
	File,                 // org.matrix.msc1767.file
	Image,                // org.matrix.msc1767.image
	Video,                // org.matrix.msc1767.video
	Voice,                // org.matrix.msc3245.voice.v2
	UnstablePollStart,    // org.matrix.msc3381.poll.start
	Beacon,               // org.matrix.msc3672.beacon
	CallNotify,           // org.matrix.msc4075.call.notify
];

/// MSC3440 `related_by_rel_types` entries, typed at the compare boundary.
type RelTypes = SmallVec<[RelationType; 1]>;

const LIMIT_MAX: usize = 1000;
const LIMIT_DEFAULT: usize = 10;

/// # `GET /_matrix/client/r0/rooms/{roomId}/messages`
///
/// Allows paginating through room history.
///
/// - Only works if the user is joined (TODO: always allow, but only show events
///   where the user was joined, depending on `history_visibility`)
pub(crate) async fn get_message_events_route(
	State(services): State<crate::State>,
	body: RumaInline<get_message_events::v3::Request>,
) -> Result<get_message_events::v3::Response> {
	get_messages(&services, MessagesArgs {
		room_id: &body.room_id,
		sender_user: body.sender_user(),
		sender_device: body.sender_device.as_deref(),
		from: body.from.as_deref(),
		to: body.to.as_deref(),
		dir: body.dir,
		limit: Some(body.limit),
		filter: &body.filter,
		bypass_visibility: false,
	})
	.await
}

/// Paginates a room's timeline, applying the request filter and (unless
/// `bypass_visibility`) the per-user visibility and ignore filters.
///
/// Powers the client-server `/messages` route and its admin bypass twin.
pub async fn get_messages(
	services: &Services,
	args: MessagesArgs<'_>,
) -> Result<get_message_events::v3::Response> {
	let MessagesArgs {
		room_id,
		sender_user,
		sender_device,
		from,
		to,
		dir,
		limit,
		filter,
		bypass_visibility,
	} = args;

	if !services.metadata.exists(room_id).await {
		return Err!(Request(Forbidden("Room does not exist to this server")));
	}

	if !bypass_visibility
		&& !services
			.state_accessor
			.user_can_see_room(sender_user, room_id)
			.await
	{
		return Err!(Request(Forbidden("You don't have permission to view this room.")));
	}

	let from: PduCount = from
		.map(str::parse)
		.transpose()
		.map_err(|_| err!(Request(InvalidParam("Invalid `from` token."))))?
		.unwrap_or_else(|| match dir {
			| Direction::Forward => PduCount::min(),
			| Direction::Backward => PduCount::max(),
		});

	let to: Option<PduCount> = to
		.map(str::parse)
		.transpose()
		.map_err(|_| err!(Request(InvalidParam("Invalid `to` token."))))?
		.map(|to: PduCount| to.walk_to(dir));

	let limit = limit
		.map_or(LIMIT_DEFAULT, |limit| usize_from_ruma_bounded(limit, LIMIT_DEFAULT, LIMIT_MAX));

	if matches!(dir, Direction::Backward) {
		services
			.timeline
			.backfill_if_required(room_id, from)
			.await
			.log_err()
			.ok();
	}

	let requester = Requester {
		user_id: sender_user,
		device_id: sender_device,
	};

	// MSC4492: a backward page includes the event at its `from` token.
	let bound = Some(from.walk_from(dir));
	let it = match dir {
		| Direction::Forward => services
			.timeline
			.pdus(Some(requester), room_id, bound)
			.ignore_err()
			.left_stream(),

		| Direction::Backward => services
			.timeline
			.pdus_rev(Some(requester), room_id, bound)
			.ignore_err()
			.right_stream(),
	};

	let encrypted = services
		.state_accessor
		.is_encrypted_room(room_id)
		.await;

	let shortroomid = services.short.get_shortroomid(room_id).await?;
	let mut scanned = None;
	let reached_to = |count: PduCount| {
		to.is_some_and(|to| match dir {
			| Direction::Forward => count >= to,
			| Direction::Backward => count <= to,
		})
	};

	let events: Vec<_> = it
		.inspect(|(count, _)| scanned = Some(*count))
		.ready_take_while(|(count, _)| !reached_to(*count))
		.ready_filter_map(|item| event_filter(item, filter))
		.wide_filter_map(|item| related_by_filter(services, shortroomid, filter, item))
		.wide_filter_map(|item| event_filters(services, sender_user, item, bypass_visibility))
		.take(limit)
		.wide_then(|item| add_membership_unsigned(services, item, sender_user, encrypted))
		.wide_then(|item| bundled(services, requester, item))
		.collect()
		.await;

	let lazy_loading_context = lazy_loading::Context {
		user_id: sender_user,
		device_id: sender_device,
		room_id,
		token: Some(from.into_unsigned()),
		options: Some(&filter.lazy_load_options),
		mode: lazy_loading::Mode::Update,
	};

	let witness = filter
		.lazy_load_options
		.is_enabled()
		.then_async(|| lazy_loading_witness(services, &lazy_loading_context, events.iter()));

	let witness = witness.map(Option::unwrap_or_default).await;
	let view = witness
		.is_empty()
		.is_false()
		.then_async(|| members_view(services, sender_user, room_id, bypass_visibility))
		.map(Option::flatten)
		.await;

	let state = view
		.as_ref()
		.map(|view| {
			witness
				.into_iter()
				.map(move |user_id| (view, user_id))
		})
		.into_iter()
		.flatten()
		.stream()
		.broad_filter_map(async |(view, user_id)| {
			get_member_event(services, requester, view, &user_id).await
		})
		.collect()
		.await;

	// `inspect` records the rejected boundary item, distinguishing a `to` stop
	// from stream exhaustion.
	let stopped_at_to = scanned.is_some_and(reached_to);
	let exhausted = matches!(dir, Direction::Backward) && events.len() < limit && !stopped_at_to;
	let next_token = if exhausted { scanned } else { events.last().map(at!(0)) };

	let chunk = events
		.into_iter()
		.map(at!(1))
		.map(Event::into_format)
		.collect();

	Ok(get_message_events::v3::Response {
		start: from.to_string(),
		end: next_token.map(|count| count.token_past(dir).to_string()),
		chunk,
		state,
	})
}

pub(crate) async fn lazy_loading_witness<'a, I>(
	services: &Services,
	lazy_loading_context: &lazy_loading::Context<'_>,
	events: I,
) -> Witness
where
	I: Iterator<Item = &'a PdusIterItem> + Clone + Send,
{
	let oldest = events
		.clone()
		.map(|(count, _)| count)
		.copied()
		.min()
		.unwrap_or_else(PduCount::max);

	let newest = events
		.clone()
		.map(|(count, _)| count)
		.copied()
		.max()
		.unwrap_or_else(PduCount::max);

	let receipts = services.read_receipt.readreceipts_since(
		lazy_loading_context.room_id,
		oldest.into_unsigned(),
		Some(newest.into_unsigned()),
	);

	pin_mut!(receipts);
	let witness: Witness = events
		.stream()
		.map(ref_at!(1))
		.map(Event::sender)
		.map(ToOwned::to_owned)
		.chain(
			receipts
				.ready_take_while(|(_, c, _)| *c <= newest.into_unsigned())
				.map(|(user_id, ..)| user_id.to_owned()),
		)
		.collect()
		.await;

	services
		.lazy_loading
		.witness_retain(witness, lazy_loading_context)
		.await
}

/// Selects the state lazily loaded members are read from.
///
/// It is the state the requester may read, which for a former member is the one
/// at the end of their last join. An admin reads the current state. The view
/// keeps its version once resolved, as each member is a read of its own.
#[tracing::instrument(level = "trace", skip_all)]
async fn members_view(
	services: &Services,
	sender_user: &UserId,
	room_id: &RoomId,
	bypass_visibility: bool,
) -> Option<StateView> {
	let current = || {
		services
			.state
			.get_room_shortstatehash(room_id)
			.map_ok(StateView::from)
			.map_ok(Some)
	};

	let visible = || {
		services
			.state_accessor
			.user_visible_state(sender_user, room_id, None)
	};

	bypass_visibility
		.then_async(current)
		.unwrap_or_else_async(visible)
		.await
		.inspect_err(
			|error| warn!(%room_id, %sender_user, %error, "Unreadable state for lazily loaded members"),
		)
		.ok()
		.flatten()
		.map_async(|view| services.state_accessor.route_view(view))
		.await
}

async fn get_member_event(
	services: &Services,
	requester: Requester<'_>,
	view: &StateView,
	user_id: &UserId,
) -> Option<Raw<AnyStateEvent>> {
	services
		.state_accessor
		.view_get(view, &StateEventType::RoomMember, user_id.as_str())
		.map_ok(|event| event.served_unfolded_to(Some(requester)))
		.map_ok(Event::into_format)
		.await
		.ok()
}

pub(crate) async fn event_filters(
	services: &Services,
	user_id: &UserId,
	item: PdusIterItem,
	bypass_visibility: bool,
) -> Option<PdusIterItem> {
	if bypass_visibility {
		return Some(item);
	}

	let item = ignored_filter(services, item, user_id).await?;
	let item = visibility_filter(services, item, user_id).await?;

	Some(item)
}

/// MSC3440 `related_by_*`: include an event only when another event relates
/// to it matching the filter's reverse-relation criteria. A no-op stage when
/// the filter carries neither field.
pub(crate) async fn related_by_filter(
	services: &Services,
	shortroomid: ShortRoomId,
	filter: &RoomEventFilter,
	item: PdusIterItem,
) -> Option<PdusIterItem> {
	if filter.related_by_senders.is_empty() && filter.related_by_rel_types.is_empty() {
		return Some(item);
	}

	let rel_types: RelTypes = filter
		.related_by_rel_types
		.iter()
		.map(String::as_str)
		.map(RelationType::from)
		.collect();

	let (count, _) = &item;
	let target = PduId { shortroomid, count: *count };

	services
		.pdu_metadata
		.has_incoming_relation(target, &filter.related_by_senders, &rel_types)
		.await
		.then_some(item)
}

#[inline]
pub(crate) async fn ignored_filter(
	services: &Services,
	item: PdusIterItem,
	user_id: &UserId,
) -> Option<PdusIterItem> {
	let (_, ref pdu) = item;

	is_ignored_pdu(services, pdu, user_id)
		.await
		.is_false()
		.then_some(item)
}

#[inline]
pub(crate) async fn is_ignored_pdu<Pdu>(
	services: &Services,
	event: &Pdu,
	user_id: &UserId,
) -> bool
where
	Pdu: Event,
{
	// exclude Synapse's dummy events from bloating up response bodies. clients
	// don't need to see this.
	if event.kind().to_cow_str() == "org.matrix.dummy_event" {
		return true;
	}

	// MSC4480: an ignored sender's sticky event is never delivered, whatever its type.
	let sticky = event.sticky().is_some() && event.state_key().is_none();

	if !sticky
		&& IGNORED_MESSAGE_TYPES
			.binary_search(event.kind())
			.is_err()
	{
		return false;
	}

	is_ignored_sender(services, event.sender(), user_id).await
}

#[inline]
pub(crate) fn event_filter(item: PdusIterItem, filter: &RoomEventFilter) -> Option<PdusIterItem> {
	let (_, pdu) = &item;
	filter.matches(pdu).then_some(item)
}

/// MSC4115: stamp `unsigned.membership` on a served PDU with the requesting
/// user's membership at the time of the event. The MSC permits omitting the
/// property when calculating it is expensive, so the project restricts it to
/// encrypted rooms where membership-vs-event ordering matters for key share.
#[inline]
pub(crate) async fn annotate_membership(
	services: &Services,
	pdu: &mut PduEvent,
	user_id: &UserId,
	encrypted: bool,
) {
	if !encrypted {
		return;
	}

	let membership = services
		.state_accessor
		.user_membership_at_pdu(user_id, pdu)
		.await;

	pdu.add_membership(&membership).log_err().ok();
}

/// `annotate_membership` consume-and-return adapter for stream chains.
#[inline]
pub async fn with_membership(
	services: &Services,
	mut pdu: PduEvent,
	user_id: &UserId,
	encrypted: bool,
) -> PduEvent {
	annotate_membership(services, &mut pdu, user_id, encrypted).await;
	pdu
}

/// `with_membership` adapter for timeline-iterator items.
#[inline]
pub(crate) async fn add_membership_unsigned(
	services: &Services,
	(count, pdu): PdusIterItem,
	user_id: &UserId,
	encrypted: bool,
) -> PdusIterItem {
	(count, with_membership(services, pdu, user_id, encrypted).await)
}

#[cfg_attr(debug_assertions, tuwunel_core::ctor(unsafe))]
fn _is_sorted() {
	debug_assert!(
		IGNORED_MESSAGE_TYPES.is_sorted(),
		"IGNORED_MESSAGE_TYPES must be sorted by the developer"
	);
}
