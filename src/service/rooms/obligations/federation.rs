//! Handing an event to the federation queue.
//!
//! The event goes to the servers of the room state its record names, however
//! the room has changed since. A record naming none, and one of a purged room,
//! take the room as it is. A run reads every recipient before it stages a row,
//! so a failed read stages nothing and the record parks whole, never reaching
//! some servers only.

use std::collections::BTreeSet;

use futures::{FutureExt, TryStreamExt};
use ruma::{OwnedServerName, ServerName, UserId, events::StateEventType};
use tuwunel_core::{
	Result, debug, implement,
	itertools::Either::{Left, Right},
	smallvec::SmallVec,
	utils::{BoolExt, TryReadyExt},
};
use tuwunel_matrix::{Event, pdu::PduEvent};

use super::{Service, key::Audience};
use crate::rooms::{manifold::Version, short::ShortStateHash};

/// The servers the membership index holds for a room, ours left out.
///
/// They are owned, as the index is read whole before the pointer vouching for
/// it is.
type Servers = SmallVec<[OwnedServerName; 1]>;

/// What a pass over a room state's member cells has found so far.
///
/// A server found joined has no more of its members read, and the reads are
/// counted for the log.
#[derive(Default)]
struct Found {
	servers: BTreeSet<OwnedServerName>,
	read: usize,
}

/// The servers a federation record's event goes to, each once, ours left out.
///
/// The room's servers are those of the state `version` the record names: the
/// membership index's while the room has not moved on from that state, else
/// those of its members. The index as it is now also serves a record naming
/// none, staged before records named their state or in a room without one, and a
/// record of a purged room. A failed read of the source taken is returned, so
/// the run parks rather than hand the event to some servers only.
///
/// The room-and-target audience adds the server of the user a member event
/// targets, for a kick or a ban that server would otherwise not hear of.
#[implement(Service)]
#[tracing::instrument(
	level = "trace",
	skip_all,
	fields(
		room_id = %pdu.room_id(),
	),
)]
pub(super) async fn recipients(
	&self,
	pdu: &PduEvent,
	audience: Audience,
	version: Option<ShortStateHash>,
) -> Result<impl Iterator<Item = OwnedServerName> + Send + use<>> {
	let room_id = pdu.room_id();

	// The index is read before the pointer, and its error counts only once it is taken.
	let current: Result<Servers> = self
		.services
		.state_cache
		.try_room_servers(room_id)
		.ready_try_filter_map(|server| Ok(self.theirs(server)))
		.try_collect()
		.await;

	let servers = match self.moved_from(room_id, version).await? {
		| None => Left(current?.into_iter()),
		| Some(version) => {
			drop(current);

			let servers = self
				.servers_at(&version)
				.boxed() // cold arm
				.await?;

			Right(servers)
		},
	};

	let target = match audience {
		| Audience::Room => None,
		| Audience::RoomAndTarget => pdu
			.member_target()
			.map(UserId::server_name)
			.and_then(|server| self.theirs(server)),
	};

	let excluded = target.clone();
	let others = servers.filter(move |server| excluded.as_ref() != Some(server));

	Ok(others.chain(target))
}

/// The servers with a member joined at a version of a room's state, ours left
/// out.
///
/// A member's event is read only while its server has not been found joined. So
/// a pass reads each server's members up to the first joined one, and all of
/// them when none is.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip(self))]
async fn servers_at(
	&self,
	version: &Version,
) -> Result<impl Iterator<Item = OwnedServerName> + Send + use<>> {
	let accessor = &self.services.state_accessor;
	let Found { servers, read } = accessor
		.state_keys_with_shortids(version, &StateEventType::RoomMember)
		.try_fold(Found::default(), async |found, (state_key, shorteventid)| {
			let Some(server) = self.unfound(&found, &state_key) else {
				return Ok(found);
			};

			let joined = accessor.try_event_joined(shorteventid).await?;

			Ok(found.with(joined.then_some(server)))
		})
		.await?;

	debug!(
		room_id = %version.room_id,
		version = ?version.at,
		read,
		servers = servers.len(),
		"Read a room's servers at an earlier state."
	);

	Ok(servers.into_iter())
}

impl Found {
	fn with(mut self, server: Option<OwnedServerName>) -> Self {
		self.servers.extend(server);
		self.read = self.read.saturating_add(1);
		self
	}
}

#[implement(Service)]
fn unfound(&self, found: &Found, state_key: &str) -> Option<OwnedServerName> {
	<&UserId>::try_from(state_key)
		.ok()
		.map(UserId::server_name)
		.filter(|&server| !found.servers.contains(server))
		.and_then(|server| self.theirs(server))
}

/// A server other than ours, owned to outlive its read.
///
/// The read's names borrow its cursor, so each is owned before the next row
/// replaces it.
#[implement(Service)]
fn theirs(&self, server: &ServerName) -> Option<OwnedServerName> {
	self.services
		.globals
		.server_is_ours(server)
		.is_false()
		.then(|| server.to_owned())
}
