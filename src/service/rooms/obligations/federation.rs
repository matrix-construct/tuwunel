//! Handing an event to the federation queue.
//!
//! A run reads every recipient before it stages a row, so a failed read stages
//! nothing and the record parks whole, never reaching some servers only.

use futures::{StreamExt, TryFutureExt, TryStreamExt};
use ruma::{OwnedServerName, ServerName, UserId, events::TimelineEventType};
use tuwunel_core::{
	Result, implement,
	smallvec::SmallVec,
	utils::{BoolExt, IterStream, TryReadyExt},
};
use tuwunel_matrix::{Event, pdu::PduEvent};

use super::{Service, key::Audience};

/// The servers a federation record's event goes to, sorted and deduplicated.
pub(super) type Recipients = SmallVec<[OwnedServerName; 1]>;

/// The servers a federation record's event goes to, as the run reads them.
///
/// The room's servers come from its membership as it is now, not as it was at
/// the event. A failed read of them is returned, so the run parks rather than
/// hand the event to some of them only. Ours is left out.
#[implement(Service)]
pub(super) async fn recipients(&self, pdu: &PduEvent, audience: Audience) -> Result<Recipients> {
	let target = match audience {
		| Audience::Room => None,
		| Audience::RoomAndTarget => member_target_server(pdu),
	};

	self.services
		.state_cache
		.try_room_servers(pdu.room_id())
		.chain(target.map(Ok).into_iter().stream())
		.ready_try_filter_map(|server| Ok(self.theirs(server)))
		.try_collect()
		.map_ok(sorted)
		.await
}

/// The server of the user a member event targets, for a kick or a ban that
/// server would otherwise not hear of.
///
/// A state key that is no user ID names no server.
pub(crate) fn member_target_server(pdu: &PduEvent) -> Option<&ServerName> {
	pdu.state_key()
		.filter(|_| *pdu.kind() == TimelineEventType::RoomMember)
		.and_then(|key| <&UserId>::try_from(key).ok())
		.map(UserId::server_name)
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

fn sorted(mut servers: Recipients) -> Recipients {
	servers.sort_unstable();
	servers.dedup();
	servers
}
