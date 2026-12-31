//! Checks that a write's oldest count is held until the write commits.
//!
//! Readers follow the retired frontier, so a state position that retires ahead of
//! its write lets one pass the state before its rows are there.

use std::{iter::once, sync::Arc};

use ruma::{RoomId, UserId};
use tuwunel_core::Result;
use tuwunel_database::{keyval::KeyBuf, serialize_key};

use super::{event_state, joined_position, one_write, state_pointer};
use crate::{
	Services,
	rooms::short::{ShortEventId, ShortStateHash},
};

/// A write that moves a room's state, for [`held_through_write`] to check.
///
/// Its oldest count is that of the first state it installs.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Moves<'a> {
	pub(crate) room_id: &'a RoomId,
	pub(crate) oldest: Oldest,

	/// A member the write joins, at a position it takes after the state's.
	pub(crate) joined: Option<&'a UserId>,
}

/// Where a write's rows show the oldest state position it took.
///
/// The room's state pointer names the last one, which is not the oldest when a
/// write moves the state twice.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Oldest {
	/// In the room's state pointer, for a write that moves the room's state once.
	Pointer,

	/// In an event's row, as the state before the event, for a remote join.
	Before(ShortEventId),
}

/// Runs a write that moves a room's state, checks that its oldest state position
/// stays unretired until the write commits, and returns the position.
///
/// The check runs as the room's state pointer first notifies: the position is
/// unretired there. When `joined` names a member, it runs as their row first
/// notifies too, and their position is ahead of the frontier readers follow. Once
/// the write is done, the position is retired and the frontier has reached the
/// member's.
///
/// # Panics
///
/// Panics when a check fails, and when the write moves no pointer, shows no
/// position in its rows or does not join the member `joined` names.
pub(crate) async fn held_through_write<Write>(
	services: &Arc<Services>,
	Moves { room_id, oldest, joined }: Moves<'_>,
	write: Write,
) -> Result<ShortStateHash>
where
	Write: Future<Output = Result>,
{
	let globals = &services.globals;
	let member = joined
		.map(|user_id| serialize_key((room_id, user_id)))
		.transpose()?
		.map(|key| ("roomuserid_joined", key));

	let rows: Vec<_> = once(("roomid_shortstatehash", KeyBuf::from_slice(room_id.as_bytes())))
		.chain(member)
		.collect();

	let (room, user) = (room_id.to_owned(), joined.map(ToOwned::to_owned));
	let read = move |services: &Services| {
		let globals = &services.globals;
		let position = match oldest {
			| Oldest::Pointer => state_pointer(services, &room),
			| Oldest::Before(id) => event_state(services, id).map(|row| row.before),
		};

		let retired = position.is_some_and(|position| globals.count_retired(position));
		let joined = user
			.as_ref()
			.and_then(|user_id| joined_position(services, &room, user_id));

		(position, retired, joined, globals.pending_count())
	};

	let seen = one_write(services, &rows, write, read).await?;
	let frontier = globals.current_count();
	let joined_at = joined.and_then(|user_id| joined_position(services, room_id, user_id));

	for probe in &seen {
		let (position, retired, joined, pending) = probe
			.as_ref()
			.expect("a row the write moves never notified");

		let position = position.expect("the write's rows show no state position");

		assert!(!retired, "position {position} retired before its write committed");
		assert!(pending.start < position, "the frontier passed position {position}");
		assert_eq!(*joined, joined_at, "the member's position changed after the write");
		assert!(
			joined.is_none_or(|joined| position < joined && joined <= pending.end),
			"the member's position {joined:?} is not one taken after {position}"
		);
	}

	let position = seen[0]
		.as_ref()
		.and_then(|(position, ..)| *position)
		.expect("the pointer's probe is the first");

	assert!(globals.count_retired(position), "position {position} never retired");
	assert_eq!(joined_at.is_some(), joined.is_some(), "the write joined no such member");
	assert!(joined_at <= Some(frontier), "the frontier stays behind the member's position");

	Ok(position)
}
