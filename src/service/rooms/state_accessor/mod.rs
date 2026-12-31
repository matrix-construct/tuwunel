//! Reads room-state snapshots and evaluates state-based access policy.
//!
//! The service resolves current and historical state into typed events. It also
//! centralizes visibility, redaction, erasure, invite, and tombstone decisions.

mod checked;
mod compare;
mod erased;
mod room_state;
mod route;
mod server_can;
mod state;
#[cfg(test)]
mod tests;
mod user_can;
mod view;

use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::AtomicUsize;

use async_trait::async_trait;
use futures::{FutureExt, TryFutureExt, future::try_join};
use ruma::{
	EventEncryptionAlgorithm, OwnedEventId, OwnedRoomAliasId, RoomId, UserId,
	events::{
		StateEventType,
		room::{
			avatar::RoomAvatarEventContent,
			canonical_alias::RoomCanonicalAliasEventContent,
			encryption::RoomEncryptionEventContent,
			guest_access::{GuestAccess, RoomGuestAccessEventContent},
			history_visibility::HistoryVisibility,
			join_rules::{JoinRule, RoomJoinRulesEventContent},
			member::RoomMemberEventContent,
			name::RoomNameEventContent,
			power_levels::{RoomPowerLevels, RoomPowerLevelsEventContent},
			topic::RoomTopicEventContent,
		},
	},
	room::RoomType,
};
use serde::Deserialize;
use tuwunel_core::{
	Result, err, implement,
	utils::{BoolExt, OptionExt},
};
use tuwunel_matrix::{
	Event, Pdu, StateKey,
	room::state::resolution::{FetchState, StateMap, events::RoomCreateEvent},
	room_version::rules as room_version_rules,
};

pub(crate) use self::{checked::CheckedState, user_can::RedactionBy};
pub use self::{
	route::{Base, Resolved, Route},
	view::StateView,
};
use crate::rooms::{state::HeldState, timeline::Mapped};

/// Resolves room state and answers state-based authorization questions.
///
/// Accessors share the state, timeline, short-ID, and membership services so
/// callers use one interpretation of current and historical room state.
pub struct Service {
	services: Arc<crate::services::OnceServices>,

	/// Counts route resolutions, so a test can see a request resolve a handle
	/// once.
	#[cfg(test)]
	routes: AtomicUsize,
}

#[derive(Deserialize)]
struct CreateRoomType {
	#[serde(rename = "type")]
	room_type: Option<RoomType>,
}

#[async_trait]
impl crate::Service for Service {
	fn build(args: &crate::Args<'_>) -> Result<Arc<Self>> {
		Ok(Arc::new(Self {
			services: args.services.clone(),
			#[cfg(test)]
			routes: AtomicUsize::new(0),
		}))
	}

	fn name(&self) -> &str { crate::service::make_name(std::module_path!()) }
}

impl Service {
	/// Returns the room's current create event wrapper.
	///
	/// The lookup uses the empty state key and returns an error when the event or
	/// its state snapshot cannot be resolved.
	pub async fn get_create(&self, room_id: &RoomId) -> Result<RoomCreateEvent<Pdu>> {
		self.room_state_get(room_id, &StateEventType::RoomCreate, "")
			.await
			.map(RoomCreateEvent::new)
	}

	/// Returns the room's current non-empty name.
	///
	/// Missing, invalid, and empty `m.room.name` content is reported as an error.
	pub async fn get_name(&self, room_id: &RoomId) -> Result<String> {
		self.room_state_get_content(room_id, &StateEventType::RoomName, "")
			.await
			.and_then(|c: RoomNameEventContent| {
				c.name
					.is_empty()
					.is_false()
					.then_some(c.name)
					.ok_or_else(|| err!(Request(NotFound("Empty name found in event content."))))
			})
	}

	/// Returns the room's current avatar content.
	///
	/// Missing or invalid `m.room.avatar` state is returned as an error.
	pub async fn get_avatar(&self, room_id: &RoomId) -> Result<RoomAvatarEventContent> {
		self.room_state_get_content(room_id, &StateEventType::RoomAvatar, "")
			.await
	}

	/// Returns a user's current membership event content in a room.
	///
	/// The user ID is used as the membership state key. Missing or invalid state
	/// is returned as an error.
	pub async fn get_member(
		&self,
		room_id: &RoomId,
		user_id: &UserId,
	) -> Result<RoomMemberEventContent> {
		self.room_state_get_content(room_id, &StateEventType::RoomMember, user_id.as_str())
			.await
	}

	/// Reports whether the room is world-readable.
	///
	/// Missing, unreadable, or invalid history-visibility state is treated as not
	/// world-readable.
	pub async fn is_world_readable(&self, room_id: &RoomId) -> bool {
		self.get_history_visibility(room_id).await == HistoryVisibility::WorldReadable
	}

	/// Returns the room's current history visibility.
	///
	/// Falls back to [`HistoryVisibility::Shared`] when the room has no current
	/// state or its history-visibility state is missing, unreadable, or invalid.
	pub async fn get_history_visibility(&self, room_id: &RoomId) -> HistoryVisibility {
		self.services
			.state
			.get_room_shortstatehash(room_id)
			.await
			.ok()
			.map_async(|shortstatehash| self.history_visibility(shortstatehash))
			.await
			.unwrap_or(HistoryVisibility::Shared)
	}

	/// Reports whether guest users may join the room.
	///
	/// Missing, unreadable, or invalid guest-access state is treated as denying
	/// guest joins.
	pub async fn guest_can_join(&self, room_id: &RoomId) -> bool {
		self.room_state_get_content(room_id, &StateEventType::RoomGuestAccess, "")
			.await
			.map(|c: RoomGuestAccessEventContent| c.guest_access == GuestAccess::CanJoin)
			.unwrap_or(false)
	}

	/// Returns the room's current primary canonical alias.
	///
	/// Alternate aliases are not considered. Missing state, invalid content, or
	/// an absent primary alias is returned as an error.
	pub async fn get_canonical_alias(&self, room_id: &RoomId) -> Result<OwnedRoomAliasId> {
		self.room_state_get_content(room_id, &StateEventType::RoomCanonicalAlias, "")
			.await
			.and_then(|c: RoomCanonicalAliasEventContent| {
				c.alias
					.ok_or_else(|| err!(Request(NotFound("No alias found in event content."))))
			})
	}

	/// Reads the room's primary canonical alias, keeping none apart from a
	/// failed read.
	///
	/// `None` when the room has no such alias or the event's content is invalid.
	/// An event the state names but storage lacks is an error.
	#[tracing::instrument(level = "trace", skip_all)]
	pub(crate) async fn read_canonical_alias(
		&self,
		room_id: &RoomId,
	) -> Result<Option<OwnedRoomAliasId>> {
		let snapshot = self
			.services
			.state
			.get_room_shortstatehash(room_id)
			.await?;

		self.try_state_get_content(snapshot, &StateEventType::RoomCanonicalAlias, "")
			.map_ok(|content: Option<RoomCanonicalAliasEventContent>| content?.alias)
			.await
	}

	/// Returns the room's current plain-text topic.
	///
	/// Rich-topic plain text takes precedence over the legacy field. Missing,
	/// invalid, or empty topic content is returned as an error.
	pub async fn get_room_topic(&self, room_id: &RoomId) -> Result<String> {
		self.room_state_get_content(room_id, &StateEventType::RoomTopic, "")
			.await
			.and_then(|content: RoomTopicEventContent| {
				plain_text_topic(content)
					.ok_or_else(|| err!(Request(NotFound("Empty topic found in event content."))))
			})
	}

	/// Returns the room's current join rule.
	///
	/// Any missing, unreadable, or invalid join-rules state falls back to
	/// [`JoinRule::Invite`].
	pub async fn get_join_rules(&self, room_id: &RoomId) -> JoinRule {
		self.room_state_get_content(room_id, &StateEventType::RoomJoinRules, "")
			.await
			.map_or(JoinRule::Invite, |c: RoomJoinRulesEventContent| c.join_rule)
	}

	/// Returns the room type declared by the current create event.
	///
	/// A missing create event, or a type that is absent or invalid, is returned as
	/// an error; ordinary rooms therefore do not yield a synthetic type.
	pub async fn get_room_type(&self, room_id: &RoomId) -> Result<RoomType> {
		self.room_state_get_content(room_id, &StateEventType::RoomCreate, "")
			.await
			.and_then(|CreateRoomType { room_type }| {
				room_type.ok_or_else(|| err!(Request(NotFound("No type found in event content"))))
			})
	}

	/// Returns the room's configured encryption algorithm.
	///
	/// Missing or invalid `m.room.encryption` state is returned as an error.
	pub async fn get_room_encryption(
		&self,
		room_id: &RoomId,
	) -> Result<EventEncryptionAlgorithm> {
		self.room_state_get_content(room_id, &StateEventType::RoomEncryption, "")
			.await
			.map(|content: RoomEncryptionEventContent| content.algorithm)
	}

	/// Reports whether an encryption state event is present.
	///
	/// This checks that the event can be loaded, but does not deserialize its
	/// content or validate an encryption algorithm.
	pub async fn is_encrypted_room(&self, room_id: &RoomId) -> bool {
		self.room_state_get(room_id, &StateEventType::RoomEncryption, "")
			.await
			.is_ok()
	}
}

/// Returns the effective power levels for a room.
///
/// A missing or invalid `m.room.power_levels` event falls back to the room
/// version's defaults. The create event and its room-version rules are required.
#[implement(Service)]
pub async fn get_power_levels(&self, room_id: &RoomId) -> Result<RoomPowerLevels> {
	let snapshot = self
		.services
		.state
		.get_room_shortstatehash(room_id)
		.await?;

	let base = &self.resolve(snapshot).await;
	let create = self
		.state_get(base, &StateEventType::RoomCreate, "")
		.map_ok(RoomCreateEvent::new);

	let power_levels = self
		.state_get_content(base, &StateEventType::RoomPowerLevels, "")
		.map_ok(|c: RoomPowerLevelsEventContent| c)
		.map(Result::ok)
		.map(Ok);

	let (create, power_levels) = try_join(create, power_levels).await?;

	effective_power_levels(&create, power_levels)
}

/// Returns the effective power levels of a held state map.
///
/// As [`Service::get_power_levels`], read from the events `state` names, which
/// need not be the room's current state.
#[implement(Service)]
pub async fn get_power_levels_of(
	&self,
	state: &StateMap<OwnedEventId>,
) -> Result<RoomPowerLevels> {
	let held = HeldState { services: &self.services, ids: state };
	let create = held
		.get(StateEventType::RoomCreate, StateKey::new())
		.map_ok(RoomCreateEvent::new);

	let power_levels = held
		.get(StateEventType::RoomPowerLevels, StateKey::new())
		.map(|event| event.and_then(|event| event.get_content()).ok())
		.map(Ok);

	let (create, power_levels) = try_join(create, power_levels).await?;

	effective_power_levels(&create, power_levels)
}

/// Returns the room's effective power levels and any error reading its
/// `m.room.power_levels` event.
///
/// An absent event, and one with invalid content, counts as read. One the state
/// names but storage lacks does not, and gives the room version's defaults as
/// [`Service::get_power_levels`] does.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
pub(crate) async fn read_power_levels(
	&self,
	room_id: &RoomId,
) -> Result<(RoomPowerLevels, Result)> {
	let snapshot = self
		.services
		.state
		.get_room_shortstatehash(room_id)
		.await?;

	let base = &self.resolve(snapshot).await;
	let create = self
		.state_get(base, &StateEventType::RoomCreate, "")
		.map_ok(RoomCreateEvent::new);

	let power_levels = self
		.try_state_get_content(base, &StateEventType::RoomPowerLevels, "")
		.map(Ok);

	let (create, power_levels) = try_join(create, power_levels).await?;
	let (power_levels, read) = match power_levels {
		| Ok(power_levels) => (power_levels, Ok(())),
		| Err(error) => (None, Err(error)),
	};

	effective_power_levels(&create, power_levels).map(|levels| (levels, read))
}

fn effective_power_levels(
	create: &RoomCreateEvent<Pdu>,
	power_levels: Option<RoomPowerLevelsEventContent>,
) -> Result<RoomPowerLevels> {
	let room_version = create.room_version()?;
	let rules = room_version_rules(&room_version)?;
	let creators = create.creators(&rules.authorization)?;

	Ok(RoomPowerLevels::new(power_levels.into(), &rules.authorization, creators))
}

/// Returns a user's membership content in a room's current state, as
/// [`Service::get_member`] does, given that state as `room_state_checked`
/// read it.
///
/// Every outcome is the one that function gives, except that damage from the
/// member's short ids to the event's timeline mapping is `Mapped::Damaged` where
/// that function panics, fails or reads a prefix, and a failed read keeps its own
/// error. Integrity checks read members through here, resolving a room's state
/// once for all of its members.
#[implement(Service)]
pub(crate) async fn get_member_checked(
	&self,
	state: &CheckedState,
	user_id: &UserId,
) -> Result<Mapped<RoomMemberEventContent>> {
	let event_id = self
		.state_get_id_checked(state, &StateEventType::RoomMember, user_id.as_str())
		.await?;

	let Mapped::Event(event_id) = event_id else {
		return Ok(Mapped::Damaged);
	};

	let member: Mapped<Pdu> = self
		.services
		.timeline
		.get_checked(&event_id)
		.await?;

	match member {
		| Mapped::Event(member) => member.get_content().map(Mapped::Event),
		| Mapped::Damaged => Ok(Mapped::Damaged),
	}
}

/// Checks whether the room federates, per `m.federate` in its create event.
///
/// An absent `m.federate` means the room federates, which is the spec
/// default. A missing or unparsable create event reports the same, so a
/// failed read never reports a room as non-federating.
#[implement(Service)]
pub async fn is_federating(&self, room_id: &RoomId) -> bool {
	self.get_create(room_id)
		.await
		.and_then(|create| create.federate())
		.unwrap_or(true)
}

/// Resolves room-topic content to a non-empty plain-text rendering.
///
/// The `m.topic` block's `text/plain` representation takes precedence under
/// MSC3765, followed by the legacy `topic` field. Empty values yield `None`.
pub(crate) fn plain_text_topic(content: RoomTopicEventContent) -> Option<String> {
	let topic = content
		.topic_block
		.text
		.find_plain()
		.map(ToOwned::to_owned)
		.unwrap_or(content.topic);

	topic.is_empty().is_false().then_some(topic)
}
