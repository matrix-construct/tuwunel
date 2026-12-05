//! The registrations an event concerns.
//!
//! Interest is read from the registry, the room's aliases and its membership as
//! they are at the read, not as they were at the event.

use futures::{TryStreamExt, future::ready};
use ruma::UserId;
use tuwunel_core::{
	Err, Result, implement,
	smallvec::SmallVec,
	utils::{
		BoolExt,
		stream::{IterStream, TryBroadbandExt, TryReadyExt},
	},
};
use tuwunel_matrix::{Event, pdu::Pdu};

use super::{RegistrationInfo, Registrations, Service, receivers};

/// The ids of the registrations an event concerns.
///
/// They borrow from the registry, so a caller keeping one past the guard it
/// read them under copies it first.
pub type Ids<'a> = SmallVec<[&'a str; 1]>;

/// The registrations with a URL that `pdu` concerns, as their ids.
///
/// They are read from `registrations`, under the registry's read guard the
/// caller holds; holding it through the commit that queues the event for them
/// orders that commit wholly before or after an unregister, which deletes the
/// appservice's rows under the write guard. A failed read is returned, so the caller
/// queues the event for every one of them or for none. Until the boot-time load
/// has succeeded the registry may lack registrations, so the call fails then
/// too.
#[implement(Service)]
pub(crate) async fn interested<'a>(
	&self,
	registrations: &'a Registrations,
	pdu: &Pdu,
) -> Result<Ids<'a>> {
	if self.ready().is_false() {
		return Err!("Appservice registrations have not loaded.");
	}

	let target = pdu.member_target();

	receivers(registrations)
		.try_stream()
		.broad_and_then(async |appservice| {
			let interested = self
				.is_interested(appservice, pdu, target)
				.await?;

			Ok(interested.then_some(appservice.registration.id.as_str()))
		})
		.ready_try_filter_map(Ok)
		.try_collect()
		.await
}

/// Tests whether an event concerns a registration, returning a failed read.
///
/// The sender, the member event's `target` and the room match a namespace with
/// no storage read. Otherwise a joined user of the registration suffices, and
/// the room's local aliases are read only for a registration with an alias
/// namespace. The first match decides.
#[implement(Service)]
async fn is_interested(
	&self,
	appservice: &RegistrationInfo,
	pdu: &Pdu,
	target: Option<&UserId>,
) -> Result<bool> {
	let room_id = pdu.room_id();

	if appservice.is_user_match(pdu.sender())
		|| target.is_some_and(|user_id| appservice.is_user_match(user_id))
		|| appservice.rooms.is_match(room_id.as_str())
	{
		return Ok(true);
	}

	if self
		.services
		.state_cache
		.try_appservice_in_room(room_id, appservice)
		.await?
	{
		return Ok(true);
	}

	if appservice.aliases.is_empty() {
		return Ok(false);
	}

	self.services
		.alias
		.try_local_aliases_for_room(room_id)
		.try_any(|alias| ready(appservice.aliases.is_match(alias.as_str())))
		.await
}
