use futures::{StreamExt, TryFutureExt};
use ruma::{
	OwnedUserId, RoomId, UserId,
	api::client::filter::{RoomEventFilter, UrlFilter},
	events::{
		AnySyncEphemeralRoomEvent, StaticEventContent, SyncEphemeralRoomEvent,
		receipt::ReceiptEventContent, typing::TypingEventContent,
	},
	serde::Raw,
};
use tuwunel_core::{
	Result,
	utils::{BoolExt, ReadyExt},
	warn,
};
use tuwunel_matrix::event::Matches;
use tuwunel_service::{Services, users::is_ignored};

use super::Params;

type Event = Raw<AnySyncEphemeralRoomEvent>;

/// Returns whether any ephemeral event of any room can pass the filter.
///
/// It tells before anything is read whether a sync has to wake for them.
pub(super) fn shows_any(filter: &RoomEventFilter) -> bool {
	[TypingEventContent::TYPE, ReceiptEventContent::TYPE]
		.into_iter()
		.any(|kind| can_admit(filter, kind))
}

/// Gathers the public receipts the client is due, each with its reader.
///
/// The readers are loaded as members later, so a receipt the filter hides is
/// left out here already. One is also left out when the ignore list that could
/// hide its reader cannot be read.
#[tracing::instrument(level = "trace", skip_all)]
pub(super) async fn gather_receipt_events(
	Params {
		services,
		requester,
		since,
		next_batch,
		filter,
		..
	}: Params<'_>,
	room_id: &RoomId,
) -> Vec<(OwnedUserId, Event)> {
	let filter = &filter.room.ephemeral;

	if !shows_receipts(filter, room_id) {
		return Vec::new();
	}

	services
		.read_receipt
		.readreceipts_since(room_id, since, Some(next_batch))
		.ready_filter(|&(read_user, ..)| filter.matches(read_user))
		.filter_map(async |(read_user, _, edu)| {
			let ignored = services
				.users
				.try_ignored_users(requester.user_id)
				.inspect_err(|error| warn!(%error, "Ignore list unreadable, omitting a receipt"))
				.await
				.ok()?;

			is_ignored(ignored.as_ref(), read_user)
				.is_false()
				.then(|| (read_user.to_owned(), edu))
		})
		.collect()
		.await
}

/// Returns whether a room's receipts can pass the filter.
///
/// The sender lists still decide whose receipts do.
pub(super) fn shows_receipts(filter: &RoomEventFilter, room_id: &RoomId) -> bool {
	can_admit(filter, ReceiptEventContent::TYPE) && filter.matches(room_id)
}

/// Gathers the typing notice of a room when it changed after `since`.
///
/// A notice without users is sent as well, since it tells the client that the
/// typing stopped.
#[tracing::instrument(level = "trace", skip_all)]
pub(super) async fn gather_typing_event(
	services: &Services,
	room_id: &RoomId,
	sender_user: &UserId,
	filter: &RoomEventFilter,
	since: u64,
) -> Option<Event> {
	if !can_admit(filter, TypingEventContent::TYPE) || !filter.matches(room_id) {
		return None;
	}

	let update = services
		.typing
		.last_typing_update(room_id)
		.await
		.ok()?;

	(update > since)
		.then_async(|| typing_notice(services, room_id, sender_user, filter))
		.await?
		.ok()
}

/// Builds the notice of who types in a room.
///
/// The requester's ignored users and those the filter hides are left out.
#[tracing::instrument(level = "trace", skip_all)]
async fn typing_notice(
	services: &Services,
	room_id: &RoomId,
	sender_user: &UserId,
	filter: &RoomEventFilter,
) -> Result<Event> {
	let user_ids = services
		.typing
		.typing_users_for_user(room_id, sender_user)
		.await?
		.into_iter()
		.filter(|user_id| filter.matches(&**user_id))
		.collect();

	let content = TypingEventContent { user_ids };
	let notice = Raw::new(&SyncEphemeralRoomEvent { content })?;
	let event = notice.cast_ref_unchecked().clone();

	Ok(event)
}

/// Returns whether a filter can admit ephemeral events of a type in any room.
///
/// None of them has a `url`.
fn can_admit(filter: &RoomEventFilter, kind: &str) -> bool {
	filter.matches(kind)
		&& !matches!(filter.url_filter, Some(UrlFilter::EventsWithUrl))
		&& filter
			.senders
			.as_ref()
			.is_none_or(|senders| !senders.is_empty())
		&& filter
			.rooms
			.as_ref()
			.is_none_or(|rooms| !rooms.is_empty())
}
