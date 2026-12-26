//! The servers this one goes through to join or leave a room, in order.
//!
//! A pending invite names servers of its own (MSC4125). They are asked in turn,
//! the inviter's first, and their refusal can end the search.

use std::{convert::identity, iter::once};

use futures::{StreamExt, TryStreamExt, future::ready, stream::iter};
use ruma::{
	OwnedServerName, RoomId, RoomOrAliasId, ServerName, UserId, events::AnyStrippedStateEvent,
	serde::Raw,
};
use tuwunel_core::{
	Error, Result, debug_info, debug_warn,
	either::{Left, Right},
	err, implement,
	itertools::Itertools,
	utils::{ReadyExt, shuffled, stream::IterStream},
};

use super::Service;
use crate::{
	federation::{Candidates, is_peer_refusal},
	rooms::state_cache::invite_sender,
};

/// How many of the servers an invite names are asked.
///
/// The inviting server chooses them, and each can cost a timeout.
const MAX_INVITE_SERVERS: usize = 10;

/// How many servers are asked to take a declined invite or a withdrawn knock.
///
/// Those it names come first; the rest are known from this server's own time in
/// the room and may have left it since.
const MAX_WITHDRAWAL_SERVERS: usize = 20;

/// The servers to go through, and what the user's pending invite says of them.
///
/// The invite's servers are kept apart as well, since only the refusal of one it
/// names can end a search.
#[derive(Debug, Default)]
pub(super) struct Route {
	/// Every other server to ask, in order and once each.
	pub(super) servers: Candidates,

	invite: Invitation,
}

/// Servers named by a pending invite or knock.
///
/// There are ten at most, however many the inviting server lists.
#[derive(Debug, Default)]
struct Invitation {
	/// The inviter's server, unless that is this one or no invite is pending.
	inviter: Option<OwnedServerName>,

	/// The inviter's server, then those named beside the invite.
	named: Candidates,

	/// The servers of the other senders in its state, which may have left the room.
	senders: Candidates,
}

/// The route for a user to join or knock on a room.
///
/// The servers the client named come first. Those the user's invite names
/// follow, then the server of the alias or the room ID, which is asked only when
/// the client named no other server. Without an invite the last two trade
/// places, and the names other users' invites left for the room are used only
/// when the client named no server either. Servers the configuration puts last
/// are moved to the end.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip(self))]
pub(super) async fn join_route(
	&self,
	user_id: &UserId,
	room_id: &RoomId,
	orig_room_id: Option<&RoomOrAliasId>,
	via: &[OwnedServerName],
) -> Route {
	let state = self
		.services
		.state_cache
		.invite_state(user_id, room_id)
		.await
		.unwrap_or_default();

	let invite = self.invitation(user_id, room_id, &state).await;

	// An explicit remote via is not padded, or a probe of one server would reach another.
	let unnamed = self.no_remote_server(via);
	let owners = unnamed
		.then(|| [orig_room_id.and_then(RoomOrAliasId::server_name), room_id.server_name()])
		.into_iter()
		.flatten()
		.flatten()
		.map(ToOwned::to_owned);

	let invited = invite
		.servers()
		.filter(|_| unnamed || !state.is_empty())
		.cloned();

	let others = match invite.inviter {
		| Some(_) => Left(invited.chain(owners)),
		| None => Right(owners.chain(invited)),
	};

	let last = &self
		.services
		.config
		.rooms
		.joins
		.deprioritize_servers;

	let servers = shuffled(via)
		.chain(others)
		.filter(|server| !self.services.globals.server_is_ours(server))
		.unique()
		.sorted_by_key(|server| last.is_match(server.host()))
		.collect();

	debug_info!(?servers, "Servers to join through.");

	Route { servers, invite }
}

/// The route to decline a user's invite or withdraw a knock.
///
/// The servers it names come first, then the server of the room ID and those
/// known from this server's own time in the room. Only one of them may know of
/// it, so being in backoff excludes none.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip(self))]
pub(super) async fn withdrawal_route(&self, user_id: &UserId, room_id: &RoomId) -> Route {
	let state_cache = &self.services.state_cache;
	let state = match state_cache.invite_state(user_id, room_id).await {
		| Ok(state) => state,
		| Err(_) => state_cache
			.knock_state(user_id, room_id)
			.await
			.unwrap_or_default(),
	};

	let ours = |server: &ServerName| self.services.globals.server_is_ours(server);
	let invite = self.invitation(user_id, room_id, &state).await;
	let named: Candidates = invite
		.servers()
		.cloned()
		.chain(room_id.server_name().map(ToOwned::to_owned))
		.filter(|server| !ours(server))
		.unique()
		.collect();

	let known = state_cache
		.room_servers(room_id)
		.ready_filter(|server| !ours(server) && !named.iter().any(|named| named == server))
		.map(ToOwned::to_owned);

	let servers = named
		.iter()
		.cloned()
		.stream()
		.chain(known)
		.take(MAX_WITHDRAWAL_SERVERS)
		.collect()
		.await;

	debug_info!(?servers, "Servers to ask for the withdrawal.");

	Route { servers, invite }
}

#[implement(Service)]
#[tracing::instrument(level = "debug", skip(self, state))]
async fn invitation(
	&self,
	user_id: &UserId,
	room_id: &RoomId,
	state: &[Raw<AnyStrippedStateEvent>],
) -> Invitation {
	let named: Candidates = self
		.services
		.state_cache
		.servers_invite_via(room_id)
		.collect()
		.await;

	Invitation::new(self.services.globals.server_name(), user_id, named, state)
}

#[implement(Invitation)]
fn new(
	ours: &ServerName,
	user_id: &UserId,
	named: impl IntoIterator<Item = OwnedServerName>,
	state: &[Raw<AnyStrippedStateEvent>],
) -> Self {
	let inviter = invite_sender(user_id, state)
		.map(|sender| sender.server_name().to_owned())
		.filter(|server| server != ours);

	let named: Candidates = inviter
		.iter()
		.cloned()
		.chain(named)
		.filter(|server| server != ours)
		.unique()
		.take(MAX_INVITE_SERVERS)
		.collect();

	let senders = state
		.iter()
		.filter_map(|event| event.get_field("sender").ok().flatten())
		.filter_map(|sender: &str| UserId::parse(sender).ok())
		.map(|sender| sender.server_name().to_owned())
		.filter(|server| server != ours && !named.contains(server))
		.unique()
		.take(MAX_INVITE_SERVERS.saturating_sub(named.len()))
		.collect();

	Self { inviter, named, senders }
}

/// Every server of the invitation, in the order they are asked.
///
/// Those the invite names come first, since each was in the room when it was
/// sent. A sender of older state may have left.
#[implement(Invitation)]
#[inline]
fn servers(&self) -> impl Iterator<Item = &OwnedServerName> {
	self.named.iter().chain(&self.senders)
}

/// A route that owes nothing to an invite.
///
/// No refusal is final on it, and an event goes to one server alone.
impl From<Candidates> for Route {
	fn from(servers: Candidates) -> Self { Self { servers, invite: Invitation::default() } }
}

/// Whether the route answers a pending invite whose inviter is on another server.
///
/// A room this server left can hold an invite from one of its own users, whom no
/// other server speaks for.
#[implement(Route)]
#[inline]
pub(super) fn is_invited(&self) -> bool { self.invite.inviter.is_some() }

/// The servers to send a finished event to, the one that gave its template
/// first.
///
/// Those of the invite follow, since the same event cannot take effect twice.
/// Without an invite there is no other.
#[implement(Route)]
pub(super) fn receivers(&self, first: &ServerName) -> Candidates {
	let others = self
		.invite
		.servers()
		.filter(|server| self.is_invited() && *server != first)
		.cloned();

	once(first.to_owned()).chain(others).collect()
}

/// Asks servers in turn, up to the first that answers.
///
/// The search also ends at a refusal that is final, and once `open` says that no
/// further server may be asked. When no server answers, the error is a peer's
/// refusal if there was one, and otherwise the last failure. An answer comes with
/// the refusal of a server asked before it, which the caller may still have to
/// report.
#[implement(Route)]
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn search<'a, T, Ask, Asked, Open>(
	&self,
	servers: &'a [OwnedServerName],
	open: Open,
	ask: Ask,
) -> Result<(T, Option<Error>)>
where
	T: Send,
	Ask: Fn(&'a OwnedServerName) -> Asked + Send + Sync,
	Asked: Future<Output = Result<T>> + Send,
	Open: Fn() -> bool + Send + Sync,
{
	let nobody = err!(BadServerResponse("No server available to assist."));

	let ask_next = async |(held, inviter_asked): (Error, bool), server: &'a OwnedServerName| {
		let error = match ask(server).await {
			| Err(error) => error,
			| Ok(answer) => {
				let refusal = Some(held).filter(is_peer_refusal);

				return Err(Ok((answer, refusal)));
			},
		};

		debug_warn!(%server, %error, "Server did not assist.");

		let inviter_asked = inviter_asked || self.invite.inviter.as_ref() == Some(server);
		let ends = self.is_final(inviter_asked, &error);
		let held = weightier(held, error);

		if ends {
			Err(Err(held))
		} else {
			Ok((held, inviter_asked))
		}
	};

	// The fold goes on past an error and stops at an answer, so the two trade places.
	iter(servers.iter().enumerate())
		.take_while(|(position, _)| ready(*position == 0 || open()))
		.map(|(_, server)| Ok(server))
		.try_fold((nobody, self.inviter_precedes(servers)), ask_next)
		.await
		.map_or_else(identity, |(held, _)| Err(held))
}

/// Whether the inviter's server was asked before a search of these servers.
///
/// It was when the finished event goes out first to a server that comes after it,
/// since that server gave the template only once those before it had failed.
#[implement(Route)]
fn inviter_precedes(&self, servers: &[OwnedServerName]) -> bool {
	self.servers
		.iter()
		.take_while(|server| servers.first().ne(&Some(*server)))
		.any(|server| self.invite.inviter.as_ref().eq(&Some(server)))
}

/// Whether a server's refusal ends the search.
///
/// It does when the invite names that server and the inviter's own has been
/// asked. Before that the invite may not have reached the server, which then
/// refuses a user it will soon admit; the inviter's always knows of it.
#[implement(Route)]
fn is_final(&self, inviter_asked: bool, error: &Error) -> bool {
	let Error::Federation(server, _) = error else {
		return false;
	};

	inviter_asked
		&& self.is_invited()
		&& self.invite.named.contains(server)
		&& is_peer_refusal(error)
}

/// Picks the error that says more.
///
/// A peer's refusal tells the user why, which a later timeout does not.
pub(super) fn weightier(held: Error, later: Error) -> Error {
	if is_peer_refusal(&held) && !is_peer_refusal(&later) {
		held
	} else {
		later
	}
}

#[cfg(test)]
mod tests;
