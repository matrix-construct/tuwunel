//! Selects the servers a room's history is asked of.
//!
//! Whoever answers can end the room's history early on this server, by sending
//! its create event ahead of what lies between. So the servers asked are those
//! the room's admins, its main alias or this server's operator point to, and
//! those of ordinary members only while none of these can be asked.

use std::iter::once;

use futures::{StreamExt, future::join};
use rand::seq::SliceRandom;
use ruma::{OwnedServerName, RoomId, ServerName};
use tuwunel_core::{
	Result,
	arrayvec::ArrayVec,
	at, implement,
	smallvec::SmallVec,
	utils::{IterStream, ReadyExt, StreamTools, stream::WidebandExt},
};

use super::{super::Service, BACKFILL_ATTEMPT_LIMIT};
use crate::federation::{Candidates, ShouldAttempt};

type ServerNames<'a> = SmallVec<[&'a ServerName; 3]>;

/// A room's usual servers for history, and whether every lookup behind them
/// could be read.
///
/// Without that, a server missing here may only have failed to be found.
struct Usual {
	servers: Candidates,
	complete: bool,
}

type MemberServers = ArrayVec<OwnedServerName, { BACKFILL_ATTEMPT_LIMIT.get() }>;

/// The servers to ask for a room's history, in the order to ask them.
///
/// The usual servers stand alone while one of them can be tried, or while a
/// failed read leaves it open whether there are more of them. Otherwise the
/// servers of other joined members follow them, drawn so that a server with
/// more members comes up more often.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub(super) async fn backfill_candidates(&self, room_id: &RoomId) -> Candidates {
	let Usual { servers, complete } = self.usual_candidates(room_id).await;

	if !complete {
		return servers;
	}

	let available = servers
		.iter()
		.stream()
		.any(async |server| {
			let verdict = self
				.services
				.federation
				.should_attempt(server)
				.await;

			!matches!(verdict, ShouldAttempt::No { .. })
		})
		.await;

	if available {
		return servers;
	}

	let member_servers: MemberServers = self
		.services
		.state_cache
		.room_members(room_id)
		.ready_filter(|user_id| self.may_ask(user_id.server_name()))
		.sample_by(|user_id| user_id.server_name().to_owned())
		.await;

	followed_by(servers, member_servers)
}

#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug")]
async fn usual_candidates(&self, room_id: &RoomId) -> Usual {
	let canonical_alias = self
		.services
		.state_accessor
		.read_canonical_alias(room_id);

	let power_levels = self
		.services
		.state_accessor
		.read_power_levels(room_id);

	let (canonical_alias, power_levels) = join(canonical_alias, power_levels).await;
	let complete = canonical_alias.is_ok() && matches!(power_levels, Ok((_, Ok(()))));
	let power_levels = power_levels.map(at!(0));

	let power_servers = power_levels
		.iter()
		.flat_map(|power| power.rules.privileged_creators.iter().flatten())
		.chain(power_levels.iter().flat_map(|power| {
			power
				.users
				.iter()
				.filter_map(|(user_id, level)| level.gt(&power.users_default).then_some(user_id))
		}))
		.map(|user_id| user_id.server_name());

	let canonical_room_alias_server = once(canonical_alias)
		.filter_map(Result::ok)
		.flatten()
		.map(|alias| alias.server_name().to_owned())
		.stream();

	let trusted_servers = self
		.services
		.server
		.config
		.federation
		.keys
		.trusted_servers
		.iter()
		.map(ToOwned::to_owned)
		.stream();

	shuffled(power_servers)
		.stream()
		.chain(canonical_room_alias_server)
		.chain(trusted_servers)
		.ready_filter(|server_name| self.may_ask(server_name))
		.wide_filter_map(|server_name| self.resident(room_id, server_name))
		.ready_fold(Usual { servers: Candidates::new(), complete }, Usual::with)
		.await
}

/// The server when it is in the room, or the error when that cannot be read.
///
/// `None` drops a server that is not in the room. An error reaches the fold,
/// where it keeps the members' servers out.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all, fields(%server))]
async fn resident(
	&self,
	room_id: &RoomId,
	server: OwnedServerName,
) -> Option<Result<OwnedServerName>> {
	self.services
		.state_cache
		.server_in_room_result(&server, room_id)
		.await
		.map(|resident| resident.then_some(server))
		.transpose()
}

impl Usual {
	fn with(mut self, server: Result<OwnedServerName>) -> Self {
		match server {
			| Ok(server) => self.servers.push(server),
			| Err(_) => self.complete = false,
		}

		self
	}
}

/// The distinct servers among `servers`, in a random order.
fn shuffled<'a>(
	servers: impl Iterator<Item = &'a ServerName>,
) -> impl Iterator<Item = OwnedServerName> {
	let mut servers: ServerNames<'a> = servers.collect();

	servers.sort_unstable();
	servers.dedup();
	servers.shuffle(&mut rand::rng());
	servers.into_iter().map(ToOwned::to_owned)
}

#[implement(Service)]
fn may_ask(&self, server: &ServerName) -> bool {
	!self.services.globals.server_is_ours(server)
		&& !self
			.services
			.server
			.config
			.is_forbidden_remote_server_name(server)
}

fn followed_by(mut servers: Candidates, member_servers: MemberServers) -> Candidates {
	servers.extend(member_servers);
	servers
}
