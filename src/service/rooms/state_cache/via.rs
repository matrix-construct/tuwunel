//! Routing-server hints derived from membership and invitation state.
//!
//! Power levels and joined-member distribution produce prospective routing
//! servers, while inbound invite hints are kept in a compact aggregate row.
//! The aggregate reader exposes only the final server stored for the room.

use std::{cmp::Reverse, pin::pin};

use futures::{FutureExt, Stream, StreamExt, stream::iter};
use ruma::{
	OwnedServerName, RoomId, ServerName,
	events::{StateEventType, room::power_levels::RoomPowerLevelsEventContent},
	int,
};
use tuwunel_core::{
	Result, err, implement, itertools::Itertools, result::NotFound, utils::StreamTools, warn,
};
use tuwunel_database::{Handle, deserialize_from_slice};

type Hints<'a> = Vec<&'a ServerName>;

/// Merges invitation routing hints with the room's stored row, for the caller's
/// membership write.
///
/// The existing reader exposes only the aggregate row's final server, so older
/// hints before that tail are not retained by this rewrite. Concurrent callers
/// are not serialized and can overwrite one another's read-modify-write result.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip(self, servers))]
pub(super) async fn invite_via_row(
	&self,
	room_id: &RoomId,
	servers: Vec<OwnedServerName>,
) -> Vec<u8> {
	let stored = pin!(self.servers_invite_via(room_id))
		.next()
		.await;

	sorted_with(servers, stored)
		.dedup()
		.fold(Vec::new(), |row, server| with_server(row, &server))
}

fn sorted_with(
	mut servers: Vec<OwnedServerName>,
	stored: Option<OwnedServerName>,
) -> impl Iterator<Item = OwnedServerName> {
	servers.extend(stored);
	servers.sort_unstable();
	servers.into_iter()
}

/// Appends a server to a routing row.
///
/// Servers are separated by `0xFF`, a byte no UTF-8 server name holds.
fn with_server(mut row: Vec<u8>, server: &ServerName) -> Vec<u8> {
	if !row.is_empty() {
		row.push(0xFF);
	}

	row.extend_from_slice(server.as_bytes());
	row
}

/// Selects up to five servers likely to remain useful for room routing.
///
/// The highest-power user's server is considered first, followed by servers in
/// descending joined-user count. The two sources are not deduplicated, and a
/// missing power-level event simply omits the first candidate.
///
/// See <https://spec.matrix.org/latest/appendices/#routing>.
#[implement(super::Service)]
#[tracing::instrument(skip(self), level = "trace")]
pub async fn servers_route_via(&self, room_id: &RoomId) -> Result<Vec<OwnedServerName>> {
	let most_powerful = self.most_powerful_user_server(room_id).await;

	Ok(most_powerful
		.into_iter()
		.chain(self.popular_servers(room_id).await)
		.take(5)
		.collect())
}

/// Returns the highest-power user's server when its level is at least 50.
///
/// Missing, unreadable, or malformed power-level state returns `None`.
/// Equal-power ties follow the underlying users map's iteration order.
#[implement(super::Service)]
#[tracing::instrument(skip(self), level = "trace")]
pub async fn most_powerful_user_server(&self, room_id: &RoomId) -> Option<OwnedServerName> {
	self.services
		.state_accessor
		.room_state_get_content(room_id, &StateEventType::RoomPowerLevels, "")
		.await
		.ok()
		.and_then(|content: RoomPowerLevelsEventContent| {
			content
				.users
				.into_iter()
				.max_by_key(|(_, power)| *power)
				.filter(|(_, power)| *power >= int!(50))
				.map(|(user, _)| user.server_name().to_owned())
		})
}

/// Returns participating servers ordered by descending joined-user count.
///
/// Joined members are counted per server and the resulting servers are sorted.
/// Read failures skipped by the membership stream can reduce the observed
/// counts, and equal-count ordering is unspecified.
#[implement(super::Service)]
#[tracing::instrument(skip(self), level = "trace")]
pub async fn popular_servers(&self, room_id: &RoomId) -> Vec<OwnedServerName> {
	self.room_members(room_id)
		.counts_by(|user| user.server_name().to_owned())
		.await
		.into_iter()
		.sorted_by_key(|(_, users)| Reverse(*users))
		.map(|(server, _)| server)
		.collect()
}

/// Streams the final routing hint stored under exactly this room's key.
///
/// The row stores several servers in one value, but this accessor exposes only
/// the last decoded server and therefore at most one item. A missing row yields
/// nothing, and a storage or decoding failure is logged and yields nothing.
#[implement(super::Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub fn servers_invite_via<'a>(
	&'a self,
	room_id: &'a RoomId,
) -> impl Stream<Item = OwnedServerName> + Send + 'a {
	let last_hint = move |servers: Result<Handle<'_>>| {
		servers
			.and_then(|servers| last_server(&servers))
			.present()
			.inspect_err(|error| warn!(%room_id, %error, "Unreadable invite routing hints."))
			.ok()
			.flatten()
	};

	self.db
		.roomid_inviteviaservers
		.get(room_id)
		.map(last_hint)
		.map(iter)
		.flatten_stream()
}

fn last_server(servers: &[u8]) -> Result<OwnedServerName> {
	let servers: Hints<'_> = deserialize_from_slice(servers)?;

	servers
		.last()
		.map(|&server| server.to_owned())
		.ok_or_else(|| err!(Database("Invite routing hints hold no server.")))
}
