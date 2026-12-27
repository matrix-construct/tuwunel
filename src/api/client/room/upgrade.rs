use std::{cmp::max, iter::once};

use axum::extract::State;
use futures::{FutureExt, StreamExt, TryFutureExt, TryStreamExt};
use ruma::{
	CanonicalJsonObject, OwnedEventId, OwnedRoomId, OwnedUserId, RoomId, RoomVersionId,
	ServerName, UserId,
	api::client::room::upgrade_room::v3,
	events::{
		StateEventType, TimelineEventType,
		room::{
			create::PreviousRoom,
			member::{MembershipState, RoomMemberEventContent},
			power_levels::RoomPowerLevelsEventContent,
			tombstone::RoomTombstoneEventContent,
		},
	},
	int,
	room::RoomType,
	room_version_rules::{RoomIdFormatVersion, RoomVersionRules},
};
use serde_json::{Value as JsonValue, json, to_value, value::to_raw_value};
use tuwunel_core::{
	Err, Result, debug_info, err, error, implement, info, is_less_than,
	itertools::Itertools,
	utils::{
		future::TryExtExt,
		stream::{IterStream, ReadyExt, TryIgnore, WidebandExt},
	},
};
use tuwunel_matrix::{
	Event, PduEvent, StateKey, pdu::PduBuilder,
	room::state::resolution::events::power_levels::integer_levels, room_version,
};
use tuwunel_service::{Services, rooms::timeline::RoomMutexGuard};

use crate::Ruma;

//TODO: Upgrade Ruma
const RECOMMENDED_TRANSFERABLE_STATE_EVENT_TYPES: &[StateEventType; 9] = &[
	StateEventType::RoomServerAcl,
	StateEventType::RoomEncryption,
	StateEventType::RoomName,
	StateEventType::RoomAvatar,
	StateEventType::RoomTopic,
	StateEventType::RoomGuestAccess,
	StateEventType::RoomHistoryVisibility,
	StateEventType::RoomJoinRules,
	StateEventType::RoomPowerLevels,
];

const RTC_SLOT_TYPES: [&str; 2] = ["m.rtc.slot", "org.matrix.msc4143.rtc.slot"];

#[derive(Debug)]
struct RoomUpgradeContext<'a> {
	services: &'a Services,
	sender_user: &'a UserId,
	creator: &'a UserId,
	old_room_id: &'a RoomId,
	old_state_lock: &'a RoomMutexGuard,
	old_version_rules: &'a RoomVersionRules,
	new_room_id: &'a RoomId,
	new_state_lock: &'a RoomMutexGuard,
	new_version_rules: &'a RoomVersionRules,
	additional_creators: &'a [OwnedUserId],
}

/// # `POST /_matrix/client/r0/rooms/{roomId}/upgrade`
///
/// Upgrades the room.
///
/// - Creates a replacement room
/// - Sends a tombstone event into the current room
/// - Sender user joins the room
/// - Transfers some state events
/// - Moves local aliases
/// - Modifies old room power levels to prevent users from speaking
#[tracing::instrument(level = "debug")]
pub(crate) async fn upgrade_room_route(
	State(services): State<crate::State>,
	body: Ruma<v3::Request>,
) -> Result<v3::Response> {
	let sender_user = body.sender_user();
	let new_version = &body.new_version;
	let version_rules = room_version::rules(new_version)?;

	if !services
		.config
		.supported_room_version(new_version)
	{
		return Err!(Request(UnsupportedRoomVersion(
			"This server does not support that room version.",
		)));
	}

	// Asked before the room's lock, so a slow receiver delays none of its events.
	services
		.antispam
		.user_may_create_room(sender_user)
		.await?;

	let old_room_id = &body.room_id;
	let old_state_lock = services.state.mutex.lock(old_room_id).await;

	if !services
		.state_accessor
		.user_can_tombstone(old_room_id, sender_user, &old_state_lock)
		.await
	{
		return Err!(Request(Forbidden("You are not permitted to upgrade the room.")));
	}

	let latest_event = services
		.timeline
		.latest_pdu_in_room(old_room_id)
		.await
		.ok();

	let predecessor = PreviousRoom {
		room_id: old_room_id.to_owned(),
		event_id: latest_event
			.as_ref()
			.map(Event::event_id)
			.map(ToOwned::to_owned),
	};

	debug_info!(
		%sender_user,
		%old_room_id,
		last_event = ?predecessor.event_id,
		?new_version,
		"Attempting upgrade of room..."
	);

	let creator = if services.admin.is_admin_room(&body.room_id).await {
		&services.globals.server_user
	} else {
		sender_user
	};

	let (replacement_room, state_lock) = match version_rules.room_id_format {
		| RoomIdFormatVersion::V2 =>
			upgrade_room_create(
				&services,
				creator,
				old_room_id,
				new_version,
				&version_rules,
				predecessor,
				body.additional_creators.clone(),
			)
			.await,

		| RoomIdFormatVersion::V1 =>
			upgrade_room_create_legacy(
				&services,
				creator,
				old_room_id,
				new_version,
				&version_rules,
				predecessor,
			)
			.await,
	}
	.inspect_err(|e| error!(?body, "Upgrade m.room.create event failed: {e}"))?;

	let old_room_id = &body.room_id;
	let old_version = services
		.state
		.get_room_version(old_room_id)
		.await?;
	let old_version_rules = room_version::rules(&old_version)?;

	let context = RoomUpgradeContext {
		services: &services,
		sender_user,
		creator,
		old_room_id,
		old_state_lock: &old_state_lock,
		old_version_rules: &old_version_rules,
		new_room_id: &replacement_room,
		new_state_lock: &state_lock,
		new_version_rules: &version_rules,
		additional_creators: &body.additional_creators,
	};

	if let Err(e) = context.transfer_room().await {
		error!(?e, ?context, "Room upgrade failed. Cleaning up incomplete room...");

		if let Err(e) = services
			.delete
			.delete_room(&replacement_room, false, state_lock)
			.await
		{
			error!("Additional errors while deleting incomplete room: {e}");
		}

		return Err(e);
	}

	info!(
		old_room_id = %context.old_room_id,
		new_room_id = %context.new_room_id,
		upgraded_by = %sender_user,
		"Room upgraded",
	);

	Ok(v3::Response { replacement_room })
}

#[tracing::instrument(level = "info")]
async fn upgrade_room_create(
	services: &Services,
	sender_user: &UserId,
	old_room_id: &RoomId,
	new_version: &RoomVersionId,
	version_rules: &RoomVersionRules,
	predecessor: PreviousRoom,
	additional_creators: Vec<OwnedUserId>,
) -> Result<(OwnedRoomId, RoomMutexGuard)> {
	// Get the old room creation event
	let mut content: CanonicalJsonObject = services
		.state_accessor
		.room_state_get_content(old_room_id, &StateEventType::RoomCreate, "")
		.await
		.map_err(|_| err!(Database("Found room without m.room.create event.")))?;

	content.remove("creator");
	// MSC4291: v12 create events omit the deprecated predecessor.event_id.
	let predecessor = PreviousRoom { event_id: None, ..predecessor };

	content.insert("predecessor".into(), json!(predecessor).try_into()?);
	content.insert("room_version".into(), json!(new_version).try_into()?);

	if version_rules
		.authorization
		.additional_room_creators
	{
		let additional_creators = additional_creators
			.into_iter()
			.sorted()
			.dedup()
			.collect_vec();

		content.remove("additional_creators");
		if !additional_creators.is_empty() {
			content.insert("additional_creators".into(), json!(additional_creators).try_into()?);
		}
	}

	// Validate creation event content
	let raw_content = to_raw_value(&content)?;
	if let Err(e) = serde_json::from_str::<CanonicalJsonObject>(raw_content.get()) {
		return Err!(Request(BadJson("Error forming creation event: {e}")));
	}

	let create_event_id = services
		.timeline
		.build_and_append_create_pdu(content, sender_user, None, None)
		.boxed() // size firewall
		.await?;

	// The real room_id is now the event_id.
	let room_id = OwnedRoomId::from_parts('!', create_event_id.localpart(), None)?;
	let state_lock = services.state.mutex.lock(&room_id).await;

	Ok((room_id, state_lock))
}

#[tracing::instrument(level = "info")]
async fn upgrade_room_create_legacy(
	services: &Services,
	sender_user: &UserId,
	old_room_id: &RoomId,
	new_version: &RoomVersionId,
	version_rules: &RoomVersionRules,
	predecessor: PreviousRoom,
) -> Result<(OwnedRoomId, RoomMutexGuard)> {
	// Create a replacement room
	let new_room_id = RoomId::new_v1(services.globals.server_name());
	let state_lock = services.state.mutex.lock(&new_room_id).await;
	let _short_id = services
		.short
		.get_or_create_shortroomid(&new_room_id)
		.await?;

	// Get the old room creation event
	let mut content: CanonicalJsonObject = services
		.state_accessor
		.room_state_get_content(old_room_id, &StateEventType::RoomCreate, "")
		.await
		.map_err(|_| err!(Database("Found room without m.room.create event.")))?;

	// Send a m.room.create event containing a predecessor field and the applicable
	// room_version. "creator" key no longer exists in V11+ rooms.
	if !version_rules.authorization.use_room_create_sender {
		content.insert("creator".into(), json!(&sender_user).try_into()?);
	} else {
		content.remove("creator");
	}

	content.insert("predecessor".into(), json!(predecessor).try_into()?);
	content.insert("room_version".into(), json!(new_version).try_into()?);

	// Validate creation event content
	let raw_content = to_raw_value(&content)?;
	if let Err(e) = serde_json::from_str::<CanonicalJsonObject>(raw_content.get()) {
		return Err!(Request(BadJson("Error forming creation event: {e}")));
	}

	services
		.timeline
		.build_and_append_pdu(
			PduBuilder {
				event_type: TimelineEventType::RoomCreate,
				content: to_raw_value(&content)?.into(),
				state_key: Some(StateKey::new()),
				..Default::default()
			},
			sender_user,
			&new_room_id,
			&state_lock,
		)
		.await?;

	Ok((new_room_id, state_lock))
}

#[implement(RoomUpgradeContext, params = "<'_>")]
#[tracing::instrument(level = "debug")]
async fn transfer_room(&self) -> Result {
	self.move_creator().await?;

	self.move_state_events().await?;

	self.move_space_state().await?;

	self.move_rtc_slots().await?;

	self.move_sender_user().await?;

	self.move_push_rules().await?;

	self.tombstone_old_room().await?;

	// After commitment to the tombstone above no more errors can propagate.
	self.lockdown_old_room()
		.await
		.inspect_err(|e| error!(?self, "Failed to lockdown old room: {e}"))
		.ok();

	// Last, so an appservice that knows the old room by its alias can get the tombstone.
	self.move_local_aliases().await;

	Ok(())
}

// Join the new room
#[implement(RoomUpgradeContext, params = "<'_>")]
#[tracing::instrument(level = "debug")]
async fn move_creator(&self) -> Result {
	self.move_member(self.creator).await?;

	Ok(())
}

#[implement(RoomUpgradeContext, params = "<'_>")]
#[tracing::instrument(level = "debug")]
async fn move_sender_user(&self) -> Result {
	if self.sender_user != self.creator {
		self.services
			.timeline
			.build_and_append_pdu(
				PduBuilder::state(
					self.sender_user.as_str(),
					&RoomMemberEventContent::new(MembershipState::Invite),
				),
				self.creator,
				self.new_room_id,
				self.new_state_lock,
			)
			.await?;

		self.move_member(self.sender_user).await?;
	}

	Ok(())
}

#[implement(RoomUpgradeContext, params = "<'_>")]
#[tracing::instrument(level = "debug")]
async fn move_push_rules(&self) -> Result {
	self.services
		.account_data
		.copy_room_push_rule(self.sender_user, self.old_room_id, self.new_room_id)
		.await
}

#[implement(RoomUpgradeContext, params = "<'_>")]
#[tracing::instrument(level = "debug")]
async fn move_member(&self, user_id: &UserId) -> Result {
	let old_content: RoomMemberEventContent = self
		.services
		.state_accessor
		.room_state_get_content(self.old_room_id, &StateEventType::RoomMember, user_id.as_str())
		.inspect_err(|e| error!(?self, "Missing room member event: {e}"))
		.await?;

	self.services
		.timeline
		.build_and_append_pdu(
			PduBuilder::state(user_id.as_str(), &RoomMemberEventContent {
				membership: MembershipState::Join,
				join_authorized_via_users_server: None,
				..old_content
			}),
			user_id,
			self.new_room_id,
			self.new_state_lock,
		)
		.await?;

	Ok(())
}

// Replicate transferable state events to the new room
#[implement(RoomUpgradeContext, params = "<'_>")]
#[tracing::instrument(level = "debug")]
async fn move_state_events(&self) -> Result {
	RECOMMENDED_TRANSFERABLE_STATE_EVENT_TYPES
		.iter()
		.rev()
		.stream()
		.wide_filter_map(|event_type| {
			self.services
				.state_accessor
				.room_state_get(self.old_room_id, event_type, "")
				.ok()
		})
		.ready_filter(is_copyable)
		.map(Ok)
		.try_for_each(async |event| {
			self.services
				.timeline
				.build_and_append_pdu(
					self.rebuild_state_event(&event).await?,
					self.creator,
					self.new_room_id,
					self.new_state_lock,
				)
				.inspect_err(|e| {
					error!(?event, ?self, "Failed to transfer state on upgrade: {e}");
				})
				.map_ok(|_| ())
				.await
		})
		.await
}

/// Whether the new room can take this state from the old one.
///
/// A name, avatar or topic whose content is not an object shows nothing, so the
/// new room goes without it. Such content in any other listed type fails the
/// upgrade, so the room cannot silently lose its encryption or join rules.
fn is_copyable(event: &PduEvent) -> bool {
	let is_label = matches!(
		event.kind(),
		TimelineEventType::RoomName
			| TimelineEventType::RoomAvatar
			| TimelineEventType::RoomTopic
	);

	!is_label || event.get_content::<CanonicalJsonObject>().is_ok()
}

// MSC4168: copy m.space.parent for any room, plus m.space.child when the
// old room is itself a space, into the upgraded room.
#[implement(RoomUpgradeContext, params = "<'_>")]
#[tracing::instrument(level = "debug")]
async fn move_space_state(&self) -> Result {
	let old_room_is_space = self
		.services
		.state_accessor
		.get_room_type(self.old_room_id)
		.map(|room_type| room_type.is_ok_and(|room_type| room_type == RoomType::Space))
		.await;

	let event_types: &[StateEventType] = match old_room_is_space {
		| true => &[StateEventType::SpaceParent, StateEventType::SpaceChild],
		| false => &[StateEventType::SpaceParent],
	};

	self.move_keyed_state(event_types).await
}

#[implement(RoomUpgradeContext, params = "<'_>")]
#[tracing::instrument(level = "debug")]
async fn move_rtc_slots(&self) -> Result {
	// MSC4143: copy RTC slots into the upgraded room.
	self.move_keyed_state(&RTC_SLOT_TYPES.map(StateEventType::from))
		.await
}

#[implement(RoomUpgradeContext, params = "<'_>")]
// try_for_each requires FnMut returning a nameable future; an async closure
// capturing self does not satisfy it.
#[expect(closure_returning_async_block)]
#[tracing::instrument(level = "debug")]
async fn move_keyed_state(&self, event_types: &[StateEventType]) -> Result {
	event_types
		.iter()
		.stream()
		.map(Ok)
		.try_for_each(|event_type| {
			self.services
				.state_accessor
				.room_state_keys(self.old_room_id, event_type)
				.ignore_err()
				.map(Ok)
				.try_for_each(move |state_key| async move {
					let Ok(event) = self
						.services
						.state_accessor
						.room_state_get(self.old_room_id, event_type, &state_key)
						.await
					else {
						return Ok(());
					};

					self.services
						.timeline
						.build_and_append_pdu(
							self.rebuild_state_event(&event).await?,
							self.creator,
							self.new_room_id,
							self.new_state_lock,
						)
						.inspect_err(|e| {
							error!(?event, ?self, %e, "Failed to copy keyed state");
						})
						.await
						.ok();

					Ok(())
				})
		})
		.await
}

#[implement(RoomUpgradeContext, params = "<'_>")]
#[tracing::instrument(level = "debug")]
async fn rebuild_state_event<Pdu: Event>(&self, event: &Pdu) -> Result<PduBuilder> {
	let content = match event.kind() {
		| TimelineEventType::RoomPowerLevels => {
			let new_privileges_creators = self
				.new_version_rules
				.authorization
				.explicitly_privilege_room_creators;

			let old_privileges_creators = self
				.old_version_rules
				.authorization
				.explicitly_privilege_room_creators;

			let content = event
				.get_content()
				.map_err(|e| err!(Request(BadJson("Power levels cannot be copied: {e}"))))?;

			// Only this step reads levels written as strings, which version 10 refuses.
			let content = match to_value(integer_levels(content))? {
				| content if new_privileges_creators => self.strip_creators(content),
				| content if old_privileges_creators =>
					self.promote_old_creators(content).await?,
				| content => content,
			};

			to_raw_value(&content)?
		},
		| TimelineEventType::SpaceChild | TimelineEventType::SpaceParent => {
			let content = event.get_content_as_value();

			to_raw_value(&with_via(content, self.sender_user.server_name()))?
		},
		| _ => to_raw_value(event.content())?,
	};

	Ok(PduBuilder {
		content: content.into(),
		event_type: event.kind().clone(),
		state_key: event.state_key().map(Into::into),
		..Default::default()
	})
}

/// Names `server` as the one to route through, in a copied link between rooms.
///
/// The old room's servers may not be in the new one (MSC4168). An empty or
/// missing `via` is a link taken away, which a server here would restore.
fn with_via(mut content: JsonValue, server: &ServerName) -> JsonValue {
	if let Some(via) = content
		.get_mut("via")
		.filter(|via| via.as_array().is_some_and(|via| !via.is_empty()))
	{
		*via = json!([server]);
	}

	content
}

// MSC4289: creators need no users entry, and only they may tombstone by default.
#[implement(RoomUpgradeContext, params = "<'_>")]
fn strip_creators(&self, mut content: JsonValue) -> JsonValue {
	if let Some(users) = content
		.get_mut("users")
		.and_then(JsonValue::as_object_mut)
	{
		self.additional_creators
			.iter()
			.map(AsRef::as_ref)
			.chain(once(self.creator))
			.map(UserId::as_str)
			.for_each(|user_id| {
				users.remove(user_id);
			});
	}

	if self.creator == self.sender_user
		&& content["events"]["m.room.tombstone"]
			.as_i64()
			.is_none_or(is_less_than!(150))
	{
		content["events"]["m.room.tombstone"] = json!(150);
	}

	content
}

// The new room version gives creators no implicit power.
#[implement(RoomUpgradeContext, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn promote_old_creators(&self, content: JsonValue) -> Result<JsonValue> {
	let promotable = content
		.as_object()
		.expect("power levels event content must be an object")
		.get("users")
		.is_none_or(JsonValue::is_object);

	if !promotable {
		return Ok(content);
	}

	let create = self
		.services
		.state_accessor
		.get_create(self.old_room_id)
		.await?;

	let creators = create.creators(&self.old_version_rules.authorization)?;

	Ok(promote_creators(content, creators))
}

fn promote_creators(
	mut content: JsonValue,
	creators: impl Iterator<Item = OwnedUserId>,
) -> JsonValue {
	if let Some(users) = content
		.as_object_mut()
		.expect("power levels event content must be an object")
		.entry("users")
		.or_insert(json!({}))
		.as_object_mut()
	{
		users.extend(creators.map(|user_id| (user_id.to_string(), json!(1000))));
	}

	content
}

// Moves any local aliases to the new room, each keeping its creator
#[implement(RoomUpgradeContext, params = "<'_>")]
#[tracing::instrument(level = "debug")]
async fn move_local_aliases(&self) {
	self.services
		.alias
		.local_aliases_for_room(self.old_room_id)
		.for_each(async |alias| {
			self.services
				.alias
				.move_alias_by(alias, self.new_room_id, self.creator)
				.inspect_err(|e| error!(?self, %e, "Failed to move alias"))
				.await
				.ok();
		})
		.await;
}

// Send a m.room.tombstone event to the old room to indicate that it is not
// intended to be used any further Fail if the sender does not have the required
// permissions.
#[implement(RoomUpgradeContext, params = "<'_>")]
#[tracing::instrument(level = "debug")]
async fn tombstone_old_room(&self) -> Result<OwnedEventId> {
	self.services
		.timeline
		.build_and_append_pdu(
			PduBuilder::state(StateKey::new(), &RoomTombstoneEventContent {
				body: "This room has been upgraded.".to_owned(),
				replacement_room: self.new_room_id.to_owned(),
			}),
			self.sender_user,
			self.old_room_id,
			self.old_state_lock,
		)
		.await
}

// Modify the power levels in the old room to prevent sending of events and
// inviting new users. Though a Result is returned, the callsite above treats it
// as infallible because the tombstone represents the commitment.
#[implement(RoomUpgradeContext, params = "<'_>")]
#[tracing::instrument(level = "debug")]
async fn lockdown_old_room(&self) -> Result<OwnedEventId> {
	// Get the old room power levels
	let old_content: RoomPowerLevelsEventContent = self
		.services
		.state_accessor
		.room_state_get_content(self.old_room_id, &StateEventType::RoomPowerLevels, "")
		.await
		.map_err(|_| err!(Database("Found room without m.room.power_levels event.")))?;

	let old_users_default = old_content
		.users_default
		.checked_add(int!(1))
		.ok_or_else(|| {
			err!(Request(BadJson("users_default power levels event content is not valid")))
		})?;

	// Setting events_default and invite to the greater of 50 and users_default + 1
	let new_level = max(int!(50), old_users_default);

	self.services
		.timeline
		.build_and_append_pdu(
			PduBuilder::state(StateKey::new(), &RoomPowerLevelsEventContent {
				events_default: new_level,
				invite: new_level,
				..old_content
			}),
			self.sender_user,
			self.old_room_id,
			self.old_state_lock,
		)
		.await
}
