//! Constructs and signs local room events without persisting them.
//!
//! The builder derives authorization events, depth, predecessor hashes, and
//! unsigned prior-state data from the current room. Room-version rules then
//! govern canonical hashing, signing, event IDs, and room IDs.

use std::cmp;

use futures::{StreamExt, TryStreamExt};
use ruma::{
	CanonicalJsonObject, CanonicalJsonValue, EventId, MilliSecondsSinceUnixEpoch, OwnedEventId,
	OwnedRoomId, RoomId, RoomVersionId, UserId,
	events::TimelineEventType,
	room_version_rules::{EventsReferenceFormatVersion, RoomIdFormatVersion, RoomVersionRules},
	serde::Raw,
	uint,
};
use serde_json::{from_str, value::to_raw_value};
use tuwunel_core::{
	Err, Error, Result, boxed, err, implement,
	utils::{
		IterStream, ReadyExt, TryReadyExt, millis_since_unix_epoch,
		result::NotFound,
		stream::{TryIgnore, WidebandExt},
		to_canonical_object,
	},
};
use tuwunel_matrix::{
	event::Event,
	pdu::{
		Content, EventHash, PduBuilder, PduEvent, PrevEvents, check_fields, check_local_nesting,
		check_local_size, legacy_reference,
	},
	room::state::resolution::{auth_check, events::power_levels::integer_levels},
	room_version::{self, CreateContent},
};

use super::RoomMutexGuard;

/// Builds a canonical signed PDU and its structured representation.
///
/// Up to twenty current forward extremities become predecessors; a failed read
/// of one returns its error, and a non-create event is rejected when no
/// predecessor is available. The event is authorization-checked and formatted
/// under the room version, including the version-specific room-ID rules and
/// content forms, but is not persisted here.
#[implement(super::Service)]
// cross-crate codegen firewall, query-depth firewall
#[boxed]
pub async fn create_hash_and_sign_event<'a>(
	&'a self,
	pdu_builder: PduBuilder,
	sender: &'a UserId,
	room_id: &'a RoomId,
	// Take mutex guard to make sure users get the room state mutex
	_mutex_lock: &'a RoomMutexGuard,
) -> Result<(PduEvent, CanonicalJsonObject)> {
	let PduBuilder {
		event_type,
		content,
		unsigned,
		state_key,
		redacts,
		timestamp,
		sticky,
	} = pdu_builder;

	let prev_events = self
		.compute_prev_events(room_id, &event_type)
		.await?;

	// If there was no create event yet, assume we are creating a room
	let (room_version, version_rules) = self
		.services
		.state
		.get_room_version(room_id)
		.await
		.or_else(|_| {
			if event_type == TimelineEventType::RoomCreate {
				let CreateContent { room_version } = from_str(content.json().get())?;

				Ok(room_version)
			} else {
				Err(Error::InconsistentRoomState(
					"non-create event for room of unknown version",
					room_id.to_owned(),
				))
			}
		})
		.and_then(|room_version| {
			Ok((room_version.clone(), room_version::rules(&room_version)?))
		})?;

	let content = versioned(content, &event_type, redacts.is_some(), &version_rules)?;

	let auth_events = self
		.services
		.state
		.get_auth_events(
			room_id,
			&event_type,
			sender,
			state_key.as_deref(),
			content.json(),
			&version_rules.authorization,
			true,
		)
		.await?;

	// Our depth is the maximum depth of prev_events + 1
	let depth = prev_events
		.iter()
		.stream()
		.map(Ok)
		.and_then(|event_id| self.get_pdu(event_id))
		.ready_and_then(|pdu| Ok(pdu.depth))
		.ignore_err()
		.ready_fold(uint!(0), cmp::max)
		.await
		.saturating_add(uint!(1));

	let mut unsigned = unsigned.unwrap_or_default();
	if let Some(state_key) = &state_key
		&& let Ok(prev_pdu) = self
			.services
			.state_accessor
			.room_state_get(room_id, &event_type.to_string().into(), state_key)
			.await
	{
		unsigned.insert("prev_content".to_owned(), prev_pdu.get_content_as_value());
		unsigned.insert("prev_sender".to_owned(), serde_json::to_value(prev_pdu.sender())?);
		unsigned.insert("replaces_state".to_owned(), serde_json::to_value(prev_pdu.event_id())?);
	}

	let unsigned = unsigned
		.is_empty()
		.eq(&false)
		.then_some(to_raw_value(&unsigned)?.into());

	let origin_server_ts = timestamp
		.as_ref()
		.map(MilliSecondsSinceUnixEpoch::get)
		.unwrap_or_else(|| {
			millis_since_unix_epoch()
				.try_into()
				.expect("u64 to UInt")
		});

	let mut pdu = PduEvent {
		event_id: ruma::event_id!("$thiswillbereplaced").into(),
		room_id: room_id.to_owned(),
		sender: sender.to_owned(),
		origin: Some(self.services.globals.server_name().to_owned()),
		content,
		origin_server_ts,
		kind: event_type,
		state_key,
		depth,
		redacts,
		unsigned,
		sticky,
		sticky_unstable: sticky,
		hashes: EventHash::default(),
		prev_events,
		auth_events: auth_events
			.values()
			.filter(|pdu| {
				version_rules
					.event_format
					.allow_room_create_in_auth_events
					|| *pdu.kind() != TimelineEventType::RoomCreate
			})
			.map(|pdu| pdu.event_id.clone())
			.collect(),
	};

	// Converted first: the rules would refuse a decimal level with their own code.
	let mut pdu_json = to_canonical_object(&pdu).map_err(|e| {
		err!(Request(BadJson(warn!("Failed to convert PDU to canonical JSON: {e}"))))
	})?;

	auth_check(&version_rules, &pdu, self, &auth_events)
		.await?
		.into_result()?;

	// room v12 and above removed the placeholder "room_id" field from m.room.create
	if !version_rules
		.event_format
		.require_room_create_room_id
		&& pdu.kind == TimelineEventType::RoomCreate
	{
		pdu_json.remove("room_id");
	}

	// Room v1 and v2 events are signed over the hashes in their references
	if matches!(version_rules.events_reference_format, EventsReferenceFormatVersion::V1) {
		for (field, event_ids) in
			[("prev_events", &*pdu.prev_events), ("auth_events", &*pdu.auth_events)]
		{
			let references = self
				.legacy_references(event_ids, &room_version)
				.await?;

			pdu_json.insert(field.into(), references);
		}
	}

	pdu.event_id = self
		.services
		.server_keys
		.gen_id_hash_and_sign_event(&mut pdu_json, &room_version)?;

	// Room id is event id for V12+
	if matches!(version_rules.room_id_format, RoomIdFormatVersion::V2)
		&& pdu.kind == TimelineEventType::RoomCreate
	{
		pdu.room_id = OwnedRoomId::from_parts('!', pdu.event_id.localpart(), None)?;
		pdu_json.insert("room_id".into(), CanonicalJsonValue::String(pdu.room_id.clone().into()));
	}

	check_local_size(&pdu_json, &room_version)?;
	check_local_nesting(&pdu_json)?;
	check_fields(&pdu_json, &version_rules.event_format)?;

	Ok((pdu, pdu_json))
}

/// Puts the content of a local event in the form its room's version calls for.
///
/// Before version 10 the rules read a power level written as text, which no
/// server may send, so it becomes the integer it stands for. Before version 11
/// a redaction names its target at the top level alone, so a target `lifted`
/// there leaves the content. Content that is not canonical JSON stays as it is,
/// for the event's own check to refuse.
fn versioned(
	content: Content,
	event_type: &TimelineEventType,
	lifted: bool,
	rules: &RoomVersionRules,
) -> Result<Content> {
	let rewrite: fn(CanonicalJsonObject) -> CanonicalJsonObject = match event_type {
		| TimelineEventType::RoomPowerLevels if !rules.authorization.integer_power_levels =>
			integer_levels,
		| TimelineEventType::RoomRedaction if lifted && !rules.redaction.content_field_redacts =>
			without_target,
		| _ => return Ok(content),
	};

	let Ok(object) = content.deserialize() else {
		return Ok(content);
	};

	Raw::new(&rewrite(object)).map_err(Into::into)
}

fn without_target(mut content: CanonicalJsonObject) -> CanonicalJsonObject {
	content.remove("redacts");
	content
}

/// Builds the room version 1 and 2 references to stored events.
///
/// An event that is not held gets an empty hash. A timeline position that has
/// lost its event, or any other failed read, returns an error.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn legacy_references(
	&self,
	event_ids: &[OwnedEventId],
	room_version: &RoomVersionId,
) -> Result<CanonicalJsonValue> {
	event_ids
		.iter()
		.stream()
		.wide_then(async |event_id| {
			let event = self.held_pdu_json(event_id).await?;

			legacy_reference(event_id, event, room_version)
		})
		.try_collect()
		.await
		.map(CanonicalJsonValue::Array)
}

#[implement(super::Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn held_pdu_json(&self, event_id: &EventId) -> Result<Option<CanonicalJsonObject>> {
	let event = self.get_pdu_json(event_id).await.present()?;

	if event.is_some() || self.get_pdu_id(event_id).await.is_missing() {
		return Ok(event);
	}

	Err!(Database("{event_id} has a timeline position, and its event is lost."))
}

#[implement(super::Service)]
async fn compute_prev_events(
	&self,
	room_id: &RoomId,
	event_type: &TimelineEventType,
) -> Result<PrevEvents> {
	// Replacing the frontier would remove an unreadable leaf without referencing it.
	let prev_events: PrevEvents = self
		.services
		.state
		.forward_extremities_checked(room_id)
		.take(20)
		.map_ok(Into::into)
		.try_collect()
		.await?;

	// An empty frontier would sign a detached event, which is valid only for a
	// room's create event; anything else would silently fork the room.
	if prev_events.is_empty() && *event_type != TimelineEventType::RoomCreate {
		return Err(self.frontierless_refusal(room_id).await);
	}

	Ok(prev_events)
}

/// Returns the error for a non-create event in a room with an empty frontier.
///
/// A room this server holds nothing of is unknown here, so the event is refused
/// as forbidden. Anything held of the room makes the empty frontier damage
/// rather than an unknown room, and a failed read is returned as it is.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip_all)]
async fn frontierless_refusal(&self, room_id: &RoomId) -> Error {
	match self.holds_room(room_id).await {
		| Err(error) => error,
		| Ok(false) => err!(Request(Forbidden("Room does not exist to this server"))),
		| Ok(true) => {
			let message =
				"cannot create a non-create event in a room with no forward extremities";

			let room_id = room_id.to_owned();

			err!(InconsistentRoomState(message, room_id))
		},
	}
}

/// Reports whether this server holds a frontier row, a state snapshot or a
/// timeline event of a room.
///
/// A failed read of any of the three is returned as the error rather than
/// taken for an absence.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn holds_room(&self, room_id: &RoomId) -> Result<bool> {
	// Any frontier row holds the room, one that cannot be decoded included.
	if self
		.services
		.state
		.has_forward_extremities(room_id)
		.await?
	{
		return Ok(true);
	}

	match self
		.services
		.state
		.get_room_shortstatehash(room_id)
		.await
	{
		| Err(error) if !error.is_missing() => Err(error),
		| Err(_) => self.has_timeline_events(room_id).await,
		| Ok(_) => Ok(true),
	}
}
