use futures::{StreamExt, pin_mut};
use ruma::{
	CanonicalJsonObject, CanonicalJsonValue, OwnedEventId, OwnedRoomId, RoomId, RoomVersionId,
};
use serde_json::value::RawValue as RawJsonValue;
use tuwunel_core::{Err, Result, err, implement, result::FlatOk};
use tuwunel_matrix::{
	event::gen_event_id, pdu::omits_room_id, room_version::rules as room_version_rules,
};

use super::room_version_of;

#[cfg(test)]
mod tests;

type Parsed = (OwnedRoomId, OwnedEventId, CanonicalJsonObject);

/// An event sent for a known room, beside its derived ID.
///
/// A caller that asked for one event compares that ID with the one it asked for.
pub(in crate::rooms) type Requested = (OwnedEventId, CanonicalJsonObject);

/// Parses an incoming event and derives its ID under its room's version.
///
/// An event for a room being joined waits on the room's federation lock until
/// the join applies, so a caller never holds or acquires that lock while
/// parsing.
#[implement(super::Service)]
#[tracing::instrument(
    name = "parse_incoming",
    level = "trace",
    skip_all,
    fields(
        len = pdu.get().len(),
    )
)]
pub async fn parse_incoming_pdu(&self, pdu: &RawJsonValue) -> Result<Parsed> {
	let value = parse_object(pdu)?;
	let room_id: OwnedRoomId = value
		.get("room_id")
		.and_then(CanonicalJsonValue::as_str)
		.map(OwnedRoomId::parse)
		.flat_ok_or(err!(Request(InvalidParam("Invalid room_id in pdu"))))?;

	let room_version = self.incoming_room_version(&room_id).await?;
	let event_id = derive_id(&value, &room_version)?;

	Ok((room_id, event_id, value))
}

/// Parses the one event sent for a request about `room_id`, as
/// [`parse_requested_pdu`] does.
///
/// The caller must not hold the room's federation lock, which the lookup of the
/// room's version can wait on.
#[implement(super::Service)]
#[tracing::instrument(level = "trace", skip_all, fields(%room_id))]
pub(in crate::rooms) async fn parse_answer(
	&self,
	room_id: &RoomId,
	pdu: &RawJsonValue,
) -> Result<Requested> {
	let room_version = self.incoming_room_version(room_id).await?;

	parse_requested_pdu(room_id, &room_version, pdu)
}

/// The version of the room an incoming event belongs to.
///
/// It is an error when this server cannot know the version. As the lookup can
/// wait on the room's federation lock, the caller must not hold that lock.
///
/// A room this server is joining for the first time has no version stored
/// until the join response is applied, and the remote join holds the room's
/// federation lock until then; an event pushed in that window, such as a
/// resident's sticky events (MSC4354), waits for the join instead of being
/// dropped. The version is read again after any wait, since a join that
/// released the lock before it was seen has installed it already. Failing
/// that, a locally-invited member's stripped state recovers the version of a
/// room we are not resident in.
#[implement(super::Service)]
#[tracing::instrument(level = "trace", skip_all, fields(%room_id))]
pub async fn incoming_room_version(&self, room_id: &RoomId) -> Result<RoomVersionId> {
	let stored = async || {
		self.services
			.state
			.get_room_version(room_id)
			.await
			.ok()
	};

	if let Some(room_version) = stored().await {
		return Ok(room_version);
	}

	if self
		.mutex_federation
		.contains(&room_id.to_owned())
	{
		drop(self.mutex_federation.lock(room_id).await);
	}

	if let Some(room_version) = stored().await {
		return Ok(room_version);
	}

	// We may not be resident (e.g. a rescinded out-of-band invite).
	self.invited_room_version(room_id)
		.await
		.ok_or_else(|| err!("Server is not in room {room_id}"))
}

/// Recover a room's version from a locally-invited member's stored stripped
/// state, for a room we are not resident in (e.g. a rescinded out-of-band
/// invite). The create event in the stripped state carries the version.
#[implement(super::Service)]
async fn invited_room_version(&self, room_id: &RoomId) -> Option<RoomVersionId> {
	let invited = self
		.services
		.state_cache
		.room_members_invited(room_id)
		.map(ToOwned::to_owned);

	pin_mut!(invited);
	while let Some(user_id) = invited.next().await {
		if self.services.globals.user_is_local(&user_id)
			&& let Ok(stripped) = self
				.services
				.state_cache
				.invite_state(&user_id, room_id)
				.await
			&& let Some(room_version) = room_version_of(&stripped)
		{
			return Some(room_version);
		}
	}

	None
}

/// Parses an event another server sent when asked about `room_id`, and derives
/// its ID.
///
/// The event must name that room. A create event may leave it out where the
/// room's version does; its own ID then has to be the room's, which
/// `PduEvent::from_measured_federation` checks.
pub(in crate::rooms) fn parse_requested_pdu(
	room_id: &RoomId,
	room_version: &RoomVersionId,
	pdu: &RawJsonValue,
) -> Result<Requested> {
	let value = parse_object(pdu)?;
	let belongs = match value.get("room_id") {
		| Some(named) => named.as_str() == Some(room_id.as_str()),
		| None => omits_room_id(&value, &room_version_rules(room_version)?),
	};

	if !belongs {
		return Err!(Request(InvalidParam("The event sent does not name room {room_id}")));
	}

	let event_id = derive_id(&value, room_version)?;

	Ok((event_id, value))
}

fn parse_object(pdu: &RawJsonValue) -> Result<CanonicalJsonObject> {
	serde_json::from_str(pdu.get()).map_err(|e| {
		err!(BadServerResponse(
			debug_error!(error = %e, ?pdu, "Error parsing an incoming event")
		))
	})
}

fn derive_id(value: &CanonicalJsonObject, room_version: &RoomVersionId) -> Result<OwnedEventId> {
	gen_event_id(value, room_version).map_err(|e| {
		err!(Request(InvalidParam("Could not convert event to canonical json: {e}")))
	})
}
