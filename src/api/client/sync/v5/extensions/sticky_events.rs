use std::collections::BTreeSet;

use ruma::{
	RoomId,
	api::client::sync::sync_events::v5::{
		ListId, ListIds,
		request::StickyEvents as Config,
		response::{StickyEvents, StickyEventsRoom},
	},
};
use tuwunel_core::{Err, Result};

use super::{Connection, Window, joined, selector};
use crate::sync::v5::range::Results;

/// Refuses a sticky events limit of zero, which MSC4480 puts below its least.
///
/// A positive limit is accepted and not applied: every unexpired sticky event
/// a room owes is delivered at once.
pub(in crate::sync::v5) fn check(request: &Config) -> Result {
	if request
		.limit
		.is_some_and(|limit| u64::from(limit).eq(&0))
	{
		return Err!(Request(BadJson("Sticky events limit must be positive.")));
	}

	Ok(())
}

/// Returns the rooms whose sticky events the client should receive.
///
/// The extension must be enabled and select the room, and the user be joined
/// there. A sticky event of any other room is no ground for a response.
pub(in crate::sync::v5) fn selected_rooms<'a>(
	conn: &Connection,
	window: &'a Window,
) -> BTreeSet<&'a RoomId> {
	let config = &conn.extensions.sticky_events;

	if !config.enabled.unwrap_or(false) {
		return BTreeSet::new();
	}

	// The extension names its lists as strings where its siblings take list ids.
	let lists: Option<ListIds> = config.lists.as_deref().map(|lists| {
		lists
			.iter()
			.map(String::as_str)
			.map(ListId::from)
			.collect()
	});

	let implicit = lists.as_deref().map(<[_]>::iter);
	let explicit = config.rooms.as_deref().map(<[_]>::iter);

	selector(conn, window, implicit, explicit)
		.filter_map(|room_id| window.get(room_id))
		.filter(|room| joined(room.membership.as_ref()))
		.map(|room| room.room_id.as_ref())
		.collect()
}

/// Collects the sticky events from the window's room ranges.
///
/// Only a selected room has any in its range, so nothing is selected again here.
pub(super) fn collect_ranges(window: &Window, ranges: &mut Results) -> StickyEvents {
	let rooms = window
		.keys()
		.filter_map(|room_id| {
			ranges
				.take_sticky(room_id)
				.map(|events| (room_id.clone(), StickyEventsRoom { events }))
		})
		.collect();

	StickyEvents { rooms }
}
