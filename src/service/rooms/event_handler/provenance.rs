use ruma::{
	CanonicalJsonObject, CanonicalJsonValue, EventId, OwnedEventId, RoomId, RoomVersionId,
	ServerName, UserId,
	events::{StateEventType, TimelineEventType, room::member::MembershipState},
	room_version_rules::RoomVersionRules,
};
use tuwunel_core::{Err, Result, boxed, debug_warn, err, implement, info, result::NotFound};
use tuwunel_matrix::{
	Event, PduEvent, room::state::resolution::events::RoomMemberEvent,
	room_version::rules as room_version_rules,
};

use crate::rooms::short::ShortStateHash;

/// Returns the ID of the create event that every event of a remote join's
/// response must follow, or none when this server holds no proof of it.
///
/// In room versions whose room ID is made from the create event, the room ID is
/// the proof. In the others it is the create event that the room's current state
/// names, unless the event stored under that ID does not verify.
///
/// Before release 2.0.0 a remote knock left a state here whose create event
/// could be missing, or stripped and so under a wrong ID. A join to such a room
/// goes on as a first join would. An unreadable state is a storage error.
#[implement(super::Service)]
#[tracing::instrument(level = "trace", skip_all, fields(%room_id))]
pub(crate) async fn known_create_id(
	&self,
	room_id: &RoomId,
	rules: &RoomVersionRules,
) -> Result<Option<OwnedEventId>> {
	if rules
		.authorization
		.room_create_event_id_as_room_id
	{
		return Ok(Some(room_id.as_event_id()?));
	}

	let Some(hash) = self
		.services
		.state
		.get_room_shortstatehash(room_id)
		.await
		.present()?
	else {
		return Ok(None);
	};

	let known = self.held_create(room_id, hash).await?;

	if known.is_none() {
		info!(%room_id, "The state held here has no create event that verifies; not using it.");
	}

	Ok(known)
}

/// Returns the create event that a state snapshot names, unless the event stored
/// under that ID does not verify as the room's.
///
/// An event whose signing key is not held does not verify. A join has by then
/// tried to acquire the keys of the create event in its response, and an error
/// here would fail each later join as well.
///
/// An event that storage lost is still the one named, since an old knock stored
/// every event that its state names. The join stores it again.
#[implement(super::Service)]
#[tracing::instrument(
	level = "trace",
	skip_all,
	fields(
		%room_id,
	),
)]
async fn held_create(
	&self,
	room_id: &RoomId,
	hash: ShortStateHash,
) -> Result<Option<OwnedEventId>> {
	let Some(event_id) = self
		.services
		.state_accessor
		.state_get_id(hash, &StateEventType::RoomCreate, "")
		.await
		.present()?
	else {
		return Ok(None);
	};

	let Some(event) = self
		.services
		.timeline
		.get_pdu_json(&event_id)
		.await
		.present()?
	else {
		return Ok(Some(event_id));
	};

	let verified = self
		.verify_create(room_id, &event_id, event)
		.await
		.inspect_err(|error| debug_warn!(%event_id, %error, "Held create event refused."))
		.is_ok();

	Ok(verified.then_some(event_id))
}

/// Verifies a stored event as the create event of the room, under the room
/// version it names itself.
///
/// The version a remote server claims for the room decides nothing here, since
/// a genuine create event fails under another version's rules.
#[implement(super::Service)]
// query-depth firewall: verification reaches the federation client
#[boxed]
#[tracing::instrument(
	level = "trace",
	skip_all,
	fields(
		%event_id,
	),
)]
async fn verify_create(
	&self,
	room_id: &RoomId,
	event_id: &EventId,
	event: CanonicalJsonObject,
) -> Result {
	let version = named_version(&event)?;
	let rules = room_version_rules(&version)?;
	let event = self
		.services
		.federation
		.format_pdu_into(event, Some(&version))
		.await;

	let (derived_id, event, _) = self
		.services
		.server_keys
		.validate_and_add_event_id_no_fetch(&event, &version)
		.await?;

	let (pdu, _) = PduEvent::from_measured_federation(room_id, &derived_id, event, &rules)?;

	if pdu.event_id() != event_id
		|| !pdu.is_type_and_state_key(&TimelineEventType::RoomCreate, "")
	{
		return Err!(Database("The room's state names {event_id} as its create event."));
	}

	Ok(())
}

fn named_version(create: &CanonicalJsonObject) -> Result<RoomVersionId> {
	create
		.get("content")
		.and_then(CanonicalJsonValue::as_object)
		.and_then(|content| content.get("room_version"))
		.map_or(Ok(RoomVersionId::V1), parse_version)
}

fn parse_version(version: &CanonicalJsonValue) -> Result<RoomVersionId> {
	version
		.as_str()
		.ok_or_else(|| err!(Database("The room version is not a string.")))
		.and_then(|version| version.try_into().map_err(Into::into))
}

/// Checks that a local user's join was sent by that user, and that the event
/// names the room's known create.
///
/// An initial join has no stored create yet, but the local sender check still
/// applies.
#[implement(super::Service)]
pub(crate) fn check_event_provenance(
	&self,
	pdu: &PduEvent,
	rules: &RoomVersionRules,
	create: Option<&EventId>,
) -> Result {
	check_local_join_sender(pdu, self.services.globals.server_name())?;
	if let Some(create) = create {
		check_create_reference(pdu, rules, create)?;
	}

	Ok(())
}

/// Refuses a local user's join that another user sent.
///
/// This server sends its own users' joins itself. The check is local admission
/// policy, not a change to the room version's authorization rules.
fn check_local_join_sender(pdu: &PduEvent, local: &ServerName) -> Result {
	if pdu.kind == TimelineEventType::RoomMember
		&& let Some(key) = pdu.state_key()
		&& key != pdu.sender().as_str()
		&& <&UserId>::try_from(key).is_ok_and(|user| user.server_name() == local)
		&& RoomMemberEvent::new(pdu).membership()? == MembershipState::Join
	{
		return Err!(Request(Forbidden("A local user's join must be sent by that user.")));
	}

	Ok(())
}

/// Checks that a create event is the known one and that any other event refers
/// to it.
///
/// In earlier room versions every non-create must explicitly refer to the
/// create. In v12 the room ID itself supplies the reference instead.
fn check_create_reference(pdu: &PduEvent, rules: &RoomVersionRules, create: &EventId) -> Result {
	let implied = rules
		.authorization
		.room_create_event_id_as_room_id;

	match pdu.kind {
		| TimelineEventType::RoomCreate if pdu.event_id() == create => Ok(()),
		| TimelineEventType::RoomCreate =>
			Err!(Request(Forbidden("The room already has a different create event."))),
		| _ if implied || pdu.auth_events().any(|id| id == create) => Ok(()),
		| _ => Err!(Request(Forbidden("The event does not refer to the room's create event."))),
	}
}

#[cfg(test)]
mod tests;
