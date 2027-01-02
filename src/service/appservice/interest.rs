//! The registrations an event concerns.
//!
//! Interest is read from the registry and the room's aliases as they are at the
//! read, and from the room's membership in the state the caller names, or at the
//! read when it names none.

use futures::{TryStreamExt, future::ready};
use ruma::{
	UserId,
	events::{StateEventType, room::member::MembershipState},
};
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
use crate::rooms::manifold::Version;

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
/// queues the event for every one of them or for none. Until every registration
/// has been loaded the registry may lack some, so the call fails then too.
///
/// The room's membership is read in `state`, or as it is now when that is
/// `None`.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
pub(crate) async fn interested<'a>(
	&self,
	registrations: &'a Registrations,
	pdu: &Pdu,
	state: Option<&Version>,
) -> Result<Ids<'a>> {
	if self.ready().is_false() {
		return Err!("Appservice registrations have not loaded.");
	}

	let target = pdu.member_target();

	receivers(registrations)
		.try_stream()
		.broad_and_then(async |appservice| {
			let interested = self
				.is_interested(appservice, pdu, target, state)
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
/// no storage read. Otherwise a user of the registration joined in `state`, or
/// now when that is `None`, suffices, and the room's local aliases are read only
/// for a registration with an alias namespace. The first match decides.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn is_interested(
	&self,
	appservice: &RegistrationInfo,
	pdu: &Pdu,
	target: Option<&UserId>,
	state: Option<&Version>,
) -> Result<bool> {
	let room_id = pdu.room_id();

	if appservice.is_user_match(pdu.sender())
		|| target.is_some_and(|user_id| appservice.is_user_match(user_id))
		|| appservice.rooms.is_match(room_id.as_str())
	{
		return Ok(true);
	}

	let joined = match state {
		| Some(version) => self.joined_at(appservice, version).await?,
		| None =>
			self.services
				.state_cache
				.try_appservice_in_room(room_id, appservice)
				.await?,
	};

	if joined {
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

/// Tests whether a registration's sender or one of its users is joined in a
/// version of a room's state.
///
/// The sender is asked for first. Only the members' events that can decide are
/// read, up to the first joined one; a failed read is returned.
#[implement(Service)]
#[tracing::instrument(
	level = "trace",
	skip_all,
	fields(
		id = %appservice.registration.id,
		version = ?version.at,
	),
)]
async fn joined_at(&self, appservice: &RegistrationInfo, version: &Version) -> Result<bool> {
	let accessor = &self.services.state_accessor;
	let sender = accessor
		.try_user_membership(version, &appservice.sender)
		.await?;

	if sender == MembershipState::Join {
		return Ok(true);
	}

	if appservice.users.is_empty() {
		return Ok(false);
	}

	let claimed = |user_id: &str| {
		<&UserId>::try_from(user_id).is_ok_and(|user_id| {
			user_id != appservice.sender && appservice.is_user_match(user_id)
		})
	};

	accessor
		.state_keys_with_shortids(version, &StateEventType::RoomMember)
		.ready_try_filter_map(|(user_id, member)| Ok(claimed(&user_id).then_some(member)))
		.and_then(|member| accessor.try_event_joined(member))
		.try_any(ready)
		.await
}
