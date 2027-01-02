//! Handing an event to the appservice queue.
//!
//! The registry and the room's aliases are taken as they are at the run, and the
//! room's membership as it is in the state the record names, however the room
//! has changed since; while it has not, the membership index answers for that
//! state. A record naming none, and one of a purged room, take the membership as
//! it is at the run too.
//!
//! A run reads every registration's interest before it stages a row, so a failed
//! read stages nothing and the record parks whole, never reaching some
//! appservices only.

use tuwunel_core::{
	Result, implement,
	utils::{OptionExt, future::OptionFutureExt},
};
use tuwunel_matrix::{Event, pdu::PduEvent};

use super::{Service, key::appservice_state};
use crate::appservice::{Ids, Registrations};

/// The appservices an appservice record's event goes to, as the run reads them
/// under `registrations`.
///
/// The registry and the room's aliases are read as they are now, and the room's
/// membership in the state the record names. While the room has not moved on
/// from that state the membership index answers for it, through its memo, as it
/// does for every reader of current members; after that the state's own members
/// do. A record naming none, staged before records named their state or in a
/// room without one, reads the membership as it is now.
///
/// The run holds `registrations` through its commit's flush, so an unregister,
/// deleting its appservice's rows under the registry's write guard, falls wholly
/// before the run or after it.
///
/// # Panics
///
/// If `value` is neither empty nor eight bytes long.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
pub(super) async fn interested<'a>(
	&self,
	registrations: &'a Registrations,
	pdu: &PduEvent,
	value: &[u8],
) -> Result<Ids<'a>> {
	let named = appservice_state(value);
	let appservice = &self.services.appservice;

	// Read before the pointer, and its error counts only once it is taken.
	let current = appservice
		.interested(registrations, pdu, None)
		.await;

	self.moved_from(pdu.room_id(), named)
		.await?
		.map_async(async |version| {
			appservice
				.interested(registrations, pdu, Some(&version))
				.await
		})
		.unwrap_or(current)
		.await
}
