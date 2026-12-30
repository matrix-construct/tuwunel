//! Check-only reads of room state.
//!
//! The live readers rebuild a room's state through typed decoders, an unchecked
//! slice and a cache of rebuilt chains, so a damaged row there panics, fails, or
//! hides behind a warm cache. Integrity checks resolve state through here
//! instead, from storage alone, where a damaged row is `Mapped::Damaged`. So is
//! a manifold row that does not decode: only a failed read ends a check.

use std::{collections::BTreeSet, str::from_utf8};

use futures::{TryFutureExt, TryStreamExt, future::ready, stream::unfold};
use ruma::{EventId, OwnedEventId, RoomId, events::StateEventType};
use tuwunel_core::{
	Err, Error, Result, implement,
	result::NotFound,
	utils::{BoolExt, u64_from_bytes},
};

use super::{Route, Service};
use crate::{
	integrity::short_ids::state::{apply, layer, visit},
	rooms::{
		manifold::Version,
		short::{ShortEventId, ShortStateHash},
		state_compressor::{CompressedState, compress_state_event, parse_compressed_state_event},
		timeline::Mapped,
	},
};

/// What one tuple's lookup finds in a state, `None` when the state lacks it.
type Found = Option<Mapped<ShortEventId>>;

/// A room's current state as the checks read it.
///
/// A legacy state is rebuilt whole before its first lookup, while a manifold
/// version's cells are each read as they are asked for.
pub(crate) enum CheckedState {
	/// A legacy snapshot, rebuilt from its diff chain.
	Legacy(CompressedState),

	/// A manifold version, by its resolved handle.
	Manifold(Version),
}

/// Finds the event one tuple holds in a room's current state, as
/// `room_state_get_id` does, from storage alone.
///
/// Every outcome is the one that function gives, except that damage it would
/// panic or fail on, or whose leading bytes a release build would accept, is
/// `Mapped::Damaged`, and a failed read keeps its own error where that function
/// wraps it. A legacy state is rebuilt before the tuple's short id is read, so
/// a damaged one is reported even for a tuple without one.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip(self))]
pub(crate) async fn room_state_get_id_checked(
	&self,
	room_id: &RoomId,
	event_type: &StateEventType,
	state_key: &str,
) -> Result<Mapped<OwnedEventId>> {
	match self.room_state_checked(room_id).await? {
		| Mapped::Damaged => Ok(Mapped::Damaged),
		| Mapped::Event(state) =>
			self.state_get_id_checked(&state, event_type, state_key)
				.await,
	}
}

/// Reads a room's current state as `room_state_get_id` does, from storage
/// alone.
///
/// A room with no current state fails as there. The state pointer and each diff
/// on its chain are decoded untrusted, so one that does not decode, a diff the
/// chain names but storage lacks, or a chain that loops is `Mapped::Damaged`,
/// where the live reader panics, fails, never returns, or in a release build
/// reads the leading bytes of a value longer than it expects. A failed read
/// keeps its own error, which the live reader wraps for a diff. The cache of
/// rebuilt chains is not read, so a warm one cannot hide damage.
///
/// A pointer to a manifold version is resolved and no cell is read yet. A meta
/// row that does not decode is damage too.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip(self))]
pub(crate) async fn room_state_checked(&self, room_id: &RoomId) -> Result<Mapped<CheckedState>> {
	let shortstatehash = self.services.db["roomid_shortstatehash"]
		.get(room_id)
		.map_ok(|value| u64_from_bytes(&value).ok())
		.await?;

	let Some(shortstatehash) = shortstatehash else {
		return Ok(Mapped::Damaged);
	};

	let route = self
		.route(shortstatehash)
		.map_ok(Some)
		.or_else(|error| ready(damage_as(error, None)))
		.await?;

	let Some(route) = route else {
		return Ok(Mapped::Damaged);
	};

	match route {
		| Route::Manifold(version) => Ok(Mapped::Event(CheckedState::Manifold(version))),
		| Route::Legacy(shortstatehash) =>
			self.full_state_checked(shortstatehash)
				.map_ok(|state| state.map(CheckedState::Legacy))
				.await,
	}
}

/// Answers `damage` for a failed manifold read that found its row but could not
/// decode it, and keeps a storage fault's error.
///
/// The database gives every storage fault as an I/O error, and a row's own
/// decoder never does.
fn damage_as<T>(error: Error, damage: T) -> Result<T> {
	error
		.is_io()
		.is_false()
		.then_some(damage)
		.ok_or(error)
}

/// Rebuilds one state from its diff chain as `load_shortstatehash_info` does.
///
/// Each diff adds its entries to its parent's state and then takes its removed
/// ones away, while a root's added entries are the whole state.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip(self))]
async fn full_state_checked(
	&self,
	shortstatehash: ShortStateHash,
) -> Result<Mapped<CompressedState>> {
	let db = &self.services.db;
	let chain = unfold((Some(shortstatehash), BTreeSet::new()), async |(next, visited)| {
		let next = next?;
		let diff = match visited.contains(&next) {
			| true => Ok(None),
			| false => layer(db, next).await,
		};

		let parent = diff
			.as_ref()
			.ok()
			.and_then(Option::as_ref)
			.and_then(|diff| diff.parent);

		Some((diff, (parent, visit(visited, next))))
	})
	.try_collect::<Vec<_>>()
	.await?;

	let state = chain
		.into_iter()
		.rev()
		.try_fold(CompressedState::new(), |state, diff| diff.map(|diff| apply(state, diff)));

	Ok(state.map_or(Mapped::Damaged, Mapped::Event))
}

/// Finds the event one tuple holds in a room's current state, as
/// `state_get_id` does, from storage alone.
///
/// A tuple the state does not hold, or in a legacy state one without a short
/// id, fails as there. A short id that does not decode, or a short event id with
/// no event id behind it or a damaged one, is `Mapped::Damaged`, where the live
/// reader fails, panics or decodes a prefix, and so is a manifold cell that does
/// not decode. A failed read keeps its own error,
/// which the live reader wraps for the event id.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip(self, state))]
pub(crate) async fn state_get_id_checked(
	&self,
	state: &CheckedState,
	event_type: &StateEventType,
	state_key: &str,
) -> Result<Mapped<OwnedEventId>> {
	let found = match state {
		| CheckedState::Legacy(state) =>
			self.compressed_shortid_checked(state, event_type, state_key)
				.await?,

		| CheckedState::Manifold(version) =>
			self.services
				.manifold
				.version_get(version, event_type, state_key)
				.map_ok(|shorteventid| shorteventid.map(Mapped::Event))
				.or_else(|error| ready(damage_as(error, Some(Mapped::Damaged))))
				.await?,
	};

	let shorteventid = match found {
		| None => return Err!(Request(NotFound("Not found in room state"))),
		| Some(Mapped::Damaged) => return Ok(Mapped::Damaged),
		| Some(Mapped::Event(shorteventid)) => shorteventid,
	};

	let event_id = self.services.db["shorteventid_eventid"]
		.get(&shorteventid.to_be_bytes())
		.map_ok(|value| event_id(&value))
		.await
		.present()?
		.flatten();

	Ok(event_id.map_or(Mapped::Damaged, Mapped::Event))
}

/// Finds one tuple's short event id in a rebuilt state.
///
/// `None` when the state does not hold the tuple; one without a short id is not
/// found.
#[implement(Service)]
async fn compressed_shortid_checked(
	&self,
	state: &CompressedState,
	event_type: &StateEventType,
	state_key: &str,
) -> Result<Found> {
	let shortstatekey = self.services.db["statekey_shortstatekey"]
		.qry(&(event_type, state_key))
		.map_ok(|value| u64_from_bytes(&value).ok())
		.await?;

	let Some(shortstatekey) = shortstatekey else {
		return Ok(Some(Mapped::Damaged));
	};

	let start = compress_state_event(shortstatekey, 0);
	let end = compress_state_event(shortstatekey, u64::MAX);
	let found = state
		.range(start..=end)
		.next()
		.copied()
		.map(parse_compressed_state_event)
		.map(|(_, shorteventid)| Mapped::Event(shorteventid));

	Ok(found)
}

fn event_id(value: &[u8]) -> Option<OwnedEventId> {
	from_utf8(value)
		.ok()
		.and_then(|id| EventId::parse(id).ok())
}
