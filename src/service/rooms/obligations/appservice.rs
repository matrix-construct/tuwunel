//! Handing an event to the appservice queue.
//!
//! A run reads every registration's interest before it stages a row, so a
//! failed read stages nothing and the record parks whole, never reaching some
//! appservices only.

use tuwunel_core::{Result, implement};
use tuwunel_matrix::pdu::PduEvent;

use super::{Service, key::appservice_state};
use crate::appservice::{Ids, Registrations};

/// The appservices an appservice record's event goes to, as the run reads them
/// under `registrations`.
///
/// The registry, the room's aliases and its membership are read as they are
/// now, not as they were at the event. The run holds `registrations` through
/// its commit's flush, so an unregister, deleting its appservice's rows under
/// the registry's write guard, falls wholly before the run or after it.
///
/// # Panics
///
/// If `value` is neither empty nor eight bytes long.
#[implement(Service)]
pub(super) async fn interested<'a>(
	&self,
	registrations: &'a Registrations,
	pdu: &PduEvent,
	value: &[u8],
) -> Result<Ids<'a>> {
	let _named = appservice_state(value);

	self.services
		.appservice
		.interested(registrations, pdu)
		.await
}
