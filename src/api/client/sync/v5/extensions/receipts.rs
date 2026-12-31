use ruma::api::client::sync::sync_events::v5::response::Receipts;

use super::{Connection, Window, selector};
use crate::sync::v5::range::Results;

pub(super) fn collect_ranges(
	conn: &Connection,
	window: &Window,
	ranges: &mut Results,
) -> Receipts {
	let config = &conn.extensions.receipts;

	let rooms = selector(conn, window, config.lists.as_deref(), config.rooms.as_deref())
		.filter_map(|room_id| {
			ranges
				.take_receipts(room_id)
				.map(|event| (room_id.to_owned(), event))
		})
		.collect();

	Receipts { rooms }
}
