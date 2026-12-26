//! Routing-server hints derived from membership and invitation state.
//!
//! Power levels and joined-member distribution produce prospective routing
//! servers, while the servers inbound invites name are kept in one row per
//! room, the newest invite's first.

use std::cmp::Reverse;

use futures::{FutureExt, Stream, stream::iter};
use ruma::{
	OwnedServerName, RoomId, ServerName,
	events::{StateEventType, room::power_levels::RoomPowerLevelsEventContent},
	int,
};
use tuwunel_core::{
	Err, Result, implement, itertools::Itertools, result::NotFound, utils::StreamTools, warn,
};
use tuwunel_database::deserialize_from_slice;

use crate::federation::Candidates;

type Hints<'a> = Vec<&'a ServerName>;

/// How many servers a room's invites are kept to name.
///
/// An invite may list any number, and each may be asked when it is answered.
const MAX_INVITE_SERVERS: usize = 10;

/// Merges the servers an invite names with those the room's row holds, for the
/// caller's membership write.
///
/// The invite's own come first, each server is kept once, and those past
/// `MAX_INVITE_SERVERS` are dropped. The caller holds the room's state lock, so
/// no other invite is merged in between. A row that cannot be decoded is
/// replaced.
///
/// # Errors
///
/// A failed read of the row, which may hold servers the write would drop.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip(self, servers))]
pub(super) async fn invite_via_row(
	&self,
	room_id: &RoomId,
	servers: Vec<OwnedServerName>,
) -> Result<Vec<u8>> {
	let stored = self.stored_via(room_id).await?;
	let row = servers
		.into_iter()
		.chain(stored)
		.unique()
		.take(MAX_INVITE_SERVERS)
		.fold(Vec::new(), |row, server| with_server(row, &server));

	Ok(row)
}

/// Reads the servers stored for a room, none when it has no row.
///
/// A row that cannot be decoded is logged and holds none; only a failed read is
/// an error.
#[implement(super::Service)]
#[tracing::instrument(level = "trace", skip(self))]
async fn stored_via(&self, room_id: &RoomId) -> Result<Candidates> {
	let row = self
		.db
		.roomid_inviteviaservers
		.get(room_id)
		.map(NotFound::present)
		.await?;

	let servers = row
		.map(|row| named_servers(&row))
		.transpose()
		.inspect_err(|error| warn!(%room_id, %error, "Unreadable invite routing hints."))
		.ok()
		.flatten()
		.unwrap_or_default();

	Ok(servers)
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

/// Streams the servers the room's invites name, the newest invite's first.
///
/// They come from the row under exactly this room's key, at most
/// `MAX_INVITE_SERVERS` of them; a row an older version wrote is sorted by name.
/// A missing row yields nothing, and a storage or decoding failure is logged and
/// yields nothing.
#[implement(super::Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub fn servers_invite_via<'a>(
	&'a self,
	room_id: &'a RoomId,
) -> impl Stream<Item = OwnedServerName> + Send + 'a {
	self.stored_via(room_id)
		.map(move |servers| {
			servers
				.inspect_err(|error| warn!(%room_id, %error, "Failed to read routing hints."))
				.unwrap_or_default()
		})
		.map(iter)
		.flatten_stream()
}

fn named_servers(row: &[u8]) -> Result<Candidates> {
	let servers: Hints<'_> = deserialize_from_slice(row)?;

	if servers.is_empty() {
		return Err!(Database("Invite routing hints hold no server."));
	}

	let servers = servers
		.into_iter()
		.take(MAX_INVITE_SERVERS)
		.map(ToOwned::to_owned)
		.collect();

	Ok(servers)
}
