use axum::extract::State;
use futures::{FutureExt, StreamExt, TryFutureExt};
use ruma::{
	CanonicalJsonObject, CanonicalJsonValue, MilliSecondsSinceUnixEpoch, OwnedEventId,
	OwnedRoomAliasId, RoomId, UserId,
	api::client::state::{
		get_state_event_for_key::{self, v3::StateEventFormat},
		get_state_events, send_state_event,
	},
	events::{
		AnyStateEvent, AnyStateEventContent, StateEventType,
		invite_permission_config::InvitePermission,
		room::{
			canonical_alias::RoomCanonicalAliasEventContent,
			history_visibility::{HistoryVisibility, RoomHistoryVisibilityEventContent},
			join_rules::{JoinRule, RoomJoinRulesEventContent},
			member::{MembershipState, RoomMemberEventContent},
			server_acl::RoomServerAclEventContent,
		},
	},
	serde::Raw,
};
use serde_json::value::to_raw_value;
use tuwunel_core::{
	Err, Result, err,
	result::NotFound,
	utils::{json::serialized_len, stream::BroadbandExt},
};
use tuwunel_matrix::{
	Event,
	event::{MESSAGE_TYPE, check_message_content},
	pdu::{Content, PduBuilder, PduEvent},
};
use tuwunel_service::{
	Services, antispam::Vetted, membership::RemoteInvite, profile::check_member_content,
	rooms::timeline::Local,
};

use crate::{
	Ruma, RumaInline, RumaResponse, notice::check_notice_rejection, utils::invite_check,
	with_membership,
};

/// # `PUT /_matrix/client/*/rooms/{roomId}/state/{eventType}/{stateKey}`
///
/// Sends a state event into the room.
pub(crate) async fn send_state_event_for_key_route(
	State(services): State<crate::State>,
	body: Ruma<send_state_event::v3::Request>,
) -> Result<send_state_event::v3::Response> {
	let sender_user = body.sender_user();

	Ok(send_state_event::v3::Response {
		event_id: send_state_event_for_key_helper(
			&services,
			sender_user,
			&body.room_id,
			&body.event_type,
			&body.body.body,
			&body.state_key,
			if body.appservice_info.is_some() {
				body.timestamp
			} else {
				None
			},
		)
		.await?,
	})
}

/// # `GET /_matrix/client/v3/rooms/{roomid}/state`
///
/// Get all state events for a room.
///
/// A caller who is not joined reads the state as of their departure if they
/// left the room, and otherwise only while its history visibility admits them.
pub(crate) async fn get_state_events_route(
	State(services): State<crate::State>,
	body: Ruma<get_state_events::v3::Request>,
) -> Result<get_state_events::v3::Response> {
	let requester = body.requester();
	let sender_user = requester.user_id;

	if !services
		.state_accessor
		.user_can_see_state_events(sender_user, &body.room_id)
		.await
	{
		return Err!(Request(Forbidden("You don't have permission to view the room state.")));
	}

	let encrypted = services
		.state_accessor
		.is_encrypted_room(&body.room_id)
		.await;

	let state = services
		.state_accessor
		.user_visible_state(sender_user, &body.room_id, None)
		.map(|result| {
			result?.ok_or_else(|| {
				err!(Request(Forbidden("You don't have permission to view the room state.")))
			})
		})
		.await?;

	let room_state = services
		.state_accessor
		.view_full_pdus(state)
		.map(Event::into_pdu)
		.map(|pdu| pdu.served_unfolded_to(Some(requester)))
		.broad_then(async |pdu| with_membership(&services, pdu, sender_user, encrypted).await)
		.map(Event::into_format)
		.collect()
		.await;

	Ok(get_state_events::v3::Response { room_state })
}

/// # `GET /_matrix/client/v3/rooms/{roomid}/state/{eventType}/{stateKey}`
///
/// Get single state event of a room with the specified state key.
///
/// The optional query parameter `?format=event|content` allows returning the
/// full room state event or just the state event's content (default behaviour).
/// A caller who is not joined reads the state as of their departure if they
/// left the room, and otherwise only while its history visibility admits them.
pub(crate) async fn get_state_events_for_key_route(
	State(services): State<crate::State>,
	body: RumaInline<get_state_event_for_key::v3::Request>,
) -> Result<get_state_event_for_key::v3::Response> {
	let requester = body.requester();
	let sender_user = requester.user_id;

	if !services
		.state_accessor
		.user_can_see_state_events(sender_user, &body.room_id)
		.await
	{
		return Err!(Request(Forbidden("You don't have permission to view the room state.")));
	}

	let failed = |e| {
		err!(Request(NotFound(debug_warn!(
			room_id = ?body.room_id,
			event_type = ?body.event_type,
			"Failed to get state event: {e}.",
		))))
	};

	let forbidden =
		|| err!(Request(Forbidden("You don't have permission to view the room state.")));

	let state = services
		.state_accessor
		.user_visible_state(sender_user, &body.room_id, None)
		.map_err(failed)
		.map(|result| result?.ok_or_else(forbidden))
		.await?;

	let event = services
		.state_accessor
		.view_get(&state, &body.event_type, &body.state_key)
		.map_err(failed)
		.map_ok(|event| event.served_unfolded_to(Some(requester)))
		.await?;

	let content = || to_raw_value(&event.get_content_as_value());
	let event_or_content = match body.format {
		| StateEventFormat::Event => Raw::<AnyStateEvent>::into_json(event.into_format()),
		| _ => content().expect("serializable JSON value"),
	};

	Ok(get_state_event_for_key::v3::Response::new(event_or_content))
}

/// # `GET /_matrix/client/v3/rooms/{roomid}/state/{eventType}`
///
/// Get single state event of a room.
///
/// The optional query parameter `?format=event|content` allows returning the
/// full room state event or just the state event's content (default behaviour).
/// A caller who is not joined reads the state as of their departure if they
/// left the room, and otherwise only while its history visibility admits them.
pub(crate) async fn get_state_events_for_empty_key_route(
	State(services): State<crate::State>,
	body: RumaInline<get_state_event_for_key::v3::Request>,
) -> Result<RumaResponse<get_state_event_for_key::v3::Response>> {
	get_state_events_for_key_route(State(services), body)
		.await
		.map(RumaResponse)
}

async fn send_state_event_for_key_helper(
	services: &Services,
	sender: &UserId,
	room_id: &RoomId,
	event_type: &StateEventType,
	json: &Raw<AnyStateEventContent>,
	state_key: &str,
	timestamp: Option<MilliSecondsSinceUnixEpoch>,
) -> Result<OwnedEventId> {
	let content = canonical_content(json)?;
	let vetted =
		allowed_to_send_state_event(services, sender, room_id, event_type, state_key, json)
			.await?;

	let pdu = PduBuilder {
		event_type: event_type.clone().into(),
		content: Content::from_raw_value(json.json()),
		state_key: Some(state_key.into()),
		timestamp,
		..Default::default()
	};

	let state_lock = services.state.mutex.lock(room_id).await;

	if *event_type == StateEventType::RoomMember {
		check_member_content_size(services, sender, room_id, state_key, &content).await?;
	}

	services
		.antispam
		.confirm_join(vetted, sender, room_id)
		.await?;

	if let Some(invitee) = services.membership.remote_invitee(&pdu) {
		return services
			.membership
			.federate_invite(RemoteInvite {
				sender,
				invitee: &invitee,
				room_id,
				invite: pdu,
				state_lock,
				answer_within: None,
			})
			.await
			.and_then(|(event_id, sent)| sent.map(|()| event_id));
	}

	let current = match state_dedup_eligible(event_type, timestamp.as_ref()) {
		| false => None,
		| true => services
			.state_accessor
			.room_state_get(room_id, event_type, state_key)
			.await
			.optional()?,
	};

	if let Some(current) = current
		&& current.sender() == sender
		&& is_duplicate_state(event_type, sender, &content, &current)?
		&& services
			.state_cache
			.is_joined(sender, room_id)
			.await
	{
		return Ok(current.event_id().to_owned());
	}

	let local = Local {
		sender,
		room_id,
		client_txn: None,
		state_lock: &state_lock,
		ask_antispam: true,
	};

	services
		.timeline
		.build_and_append_pdu_with(pdu, local)
		.await
}

/// Reads the content of a client's state event as the canonical JSON it is
/// signed in.
///
/// Read before any rule for the event's type, so a number canonical JSON cannot
/// hold has the one code everywhere.
pub(crate) fn canonical_content(json: &Raw<AnyStateEventContent>) -> Result<CanonicalJsonObject> {
	json.deserialize_as_unchecked()
		.map_err(|e| err!(Request(BadJson("Invalid state event content: {e}"))))
}

/// Refuses a client's member event that is over the configured budget, or that
/// newly stores a display name or avatar URL past its limit.
///
/// A stored name or avatar the write leaves unchanged is not bounded again, as long
/// as the whole content fits the byte cap. A missing or unreadable stored event
/// checks every value, as a first write does.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn check_member_content_size(
	services: &Services,
	sender: &UserId,
	room_id: &RoomId,
	state_key: &str,
	content: &CanonicalJsonObject,
) -> Result {
	let max_bytes = services.config.profile.member_event_max_bytes;
	let length = serialized_len(content)?;

	// A non-string value is not bounded here; the typed content rejects it.
	let string_field = |field: &str| {
		content
			.get(field)
			.and_then(CanonicalJsonValue::as_str)
	};

	let check = |displayname, avatar_url| {
		check_member_content(max_bytes, length, displayname, avatar_url)
	};

	if check(string_field("displayname"), string_field("avatar_url")).is_ok() {
		return Ok(());
	}

	let stored = services
		.state_accessor
		.room_state_get_content::<CanonicalJsonObject>(
			room_id,
			&StateEventType::RoomMember,
			state_key,
		)
		.map(Result::ok)
		.await;

	// The owner re-sending its own stored content stores nothing new.
	if sender.as_str() == state_key && stored.as_ref() == Some(content) {
		return Ok(());
	}

	let is_new = |field: &str| {
		stored
			.as_ref()
			.and_then(|stored| stored.get(field))
			.ne(&content.get(field))
	};

	let changed = |field: &str| string_field(field).filter(|_| is_new(field));

	check(changed("displayname"), changed("avatar_url"))
}

fn state_dedup_eligible(
	event_type: &StateEventType,
	timestamp: Option<&MilliSecondsSinceUnixEpoch>,
) -> bool {
	timestamp.is_none() && !matches!(event_type, StateEventType::RoomMember)
}

/// Whether an incoming state event is a content-identical resend by its own
/// author.
///
/// The caller's guard returns before `tuwunel_matrix::room::state::resolution::auth_check` runs, so every
/// conjunct gating that early return must be a version-invariant fact that can
/// only suppress a dedup, never permit one. Membership class qualifies; power
/// levels and per-type rules do not, and wanting an exact status code there is
/// a reason to move the guard after authorization rather than to add a
/// conjunct.
fn is_duplicate_state(
	event_type: &StateEventType,
	sender: &UserId,
	content: &CanonicalJsonObject,
	current: &PduEvent,
) -> Result<bool> {
	if matches!(event_type, StateEventType::RoomMember) || current.sender() != sender {
		return Ok(false);
	}

	let current_content = current.content.deserialize()?;

	Ok(current_content == *content)
}

/// Applies the server's policy for sending a state event, before the room
/// lock.
///
/// Refuses what room auth alone would allow but this server forbids: changes
/// to `m.room.create`, a server ACL that would lock this server out, admin
/// room exposure, foreign aliases, a message without its required text, and
/// membership changes the sender is barred from. A self-join of a sender already in the room comes back as
/// [`Vetted::WhileJoined`]; the caller confirms membership under the room's
/// lock.
pub(crate) async fn allowed_to_send_state_event(
	services: &Services,
	sender: &UserId,
	room_id: &RoomId,
	event_type: &StateEventType,
	state_key: &str,
	json: &Raw<AnyStateEventContent>,
) -> Result<Vetted> {
	let suspended = services.users.is_suspended(sender).await;

	if suspended && !matches!(event_type, StateEventType::RoomMember) {
		return Err!(Request(UserSuspended("Account is suspended.")));
	}

	match event_type {
		| StateEventType::RoomCreate => Err!(Request(BadJson(debug_warn!(
			?room_id,
			"You cannot update m.room.create after a room has been created."
		)))),
		| StateEventType::RoomServerAcl => validate_server_acl(services, room_id, json),
		| StateEventType::RoomEncryption => validate_encryption(services),
		| StateEventType::RoomJoinRules => validate_join_rules(services, room_id, json).await,
		| StateEventType::RoomHistoryVisibility =>
			validate_history_visibility(services, room_id, json).await,
		| StateEventType::RoomCanonicalAlias =>
			validate_canonical_alias(services, room_id, json).await,
		| StateEventType::RoomMember =>
			return validate_member(services, sender, room_id, state_key, json, suspended).await,
		| _ if event_type.to_cow_str() == MESSAGE_TYPE => check_message_content(json.json()),
		| _ => Ok(()),
	}
	.map(|()| Vetted::Settled)
}

fn validate_encryption(services: &Services) -> Result {
	services
		.config
		.encryption
		.allow
		.then_some(())
		.ok_or_else(|| err!(Request(Forbidden("Encryption is disabled on this homeserver."))))
}

fn validate_server_acl(
	services: &Services,
	room_id: &RoomId,
	json: &Raw<AnyStateEventContent>,
) -> Result {
	let acl_content = json
		.deserialize_as_unchecked::<RoomServerAclEventContent>()
		.map_err(|e| {
			err!(Request(BadJson(debug_warn!("Room server ACL event is invalid: {e}"))))
		})?;

	if acl_content.allow_is_empty() {
		return Err!(Request(BadJson(debug_warn!(
			?room_id,
			"Sending an ACL event with an empty allow key will permanently brick the room for \
			 non-tuwunel's as this equates to no servers being allowed to participate in this \
			 room."
		))));
	}

	if acl_content.deny_contains("*") && acl_content.allow_contains("*") {
		return Err!(Request(BadJson(debug_warn!(
			?room_id,
			"Sending an ACL event with a deny and allow key value of \"*\" will permanently \
			 brick the room for non-tuwunel's as this equates to no servers being allowed to \
			 participate in this room."
		))));
	}

	let server_name = services.globals.server_name();
	let self_allowed =
		acl_content.is_allowed(server_name) || acl_content.allow_contains(server_name.as_str());

	if acl_content.deny_contains("*") && !self_allowed {
		return Err!(Request(BadJson(debug_warn!(
			?room_id,
			"Sending an ACL event with a deny key value of \"*\" and without your own server \
			 name in the allow key will result in you being unable to participate in this room."
		))));
	}

	if !acl_content.allow_contains("*") && !self_allowed {
		return Err!(Request(BadJson(debug_warn!(
			?room_id,
			"Sending an ACL event for an allow key without \"*\" and without your own server \
			 name in the allow key will result in you being unable to participate in this room."
		))));
	}

	Ok(())
}

async fn validate_join_rules(
	services: &Services,
	room_id: &RoomId,
	json: &Raw<AnyStateEventContent>,
) -> Result {
	let Ok(admin_room_id) = services.admin.get_admin_room().await else {
		return Ok(());
	};

	if admin_room_id != room_id {
		return Ok(());
	}

	let join_rule = json
		.deserialize_as_unchecked::<RoomJoinRulesEventContent>()
		.map_err(|e| {
			err!(Request(BadJson(debug_warn!("Room join rules event is invalid: {e}"))))
		})?;

	if join_rule.join_rule == JoinRule::Public {
		return Err!(Request(Forbidden(
			"Admin room is a sensitive room, it cannot be made public"
		)));
	}

	Ok(())
}

async fn validate_history_visibility(
	services: &Services,
	room_id: &RoomId,
	json: &Raw<AnyStateEventContent>,
) -> Result {
	let Ok(admin_room_id) = services.admin.get_admin_room().await else {
		return Ok(());
	};

	let visibility_content = json
		.deserialize_as_unchecked::<RoomHistoryVisibilityEventContent>()
		.map_err(|e| {
			err!(Request(BadJson(debug_warn!("Room history visibility event is invalid: {e}"))))
		})?;

	if admin_room_id == room_id
		&& visibility_content.history_visibility == HistoryVisibility::WorldReadable
	{
		return Err!(Request(Forbidden(
			"Admin room is a sensitive room, it cannot be made world readable (public room \
			 history)."
		)));
	}

	Ok(())
}

async fn validate_canonical_alias(
	services: &Services,
	room_id: &RoomId,
	json: &Raw<AnyStateEventContent>,
) -> Result {
	let canonical_alias_content = json
		.deserialize_as_unchecked::<RoomCanonicalAliasEventContent>()
		.map_err(|e| {
			err!(Request(InvalidParam(debug_warn!("Room canonical alias event is invalid: {e}"))))
		})?;

	let current_aliases: Vec<OwnedRoomAliasId> = services
		.state_accessor
		.room_state_get_content::<RoomCanonicalAliasEventContent>(
			room_id,
			&StateEventType::RoomCanonicalAlias,
			"",
		)
		.await
		.ok()
		.map(|content| content.aliases().cloned().collect())
		.unwrap_or_default();

	let new_aliases = canonical_alias_content
		.aliases()
		.filter(|alias| !current_aliases.contains(alias));

	for alias in new_aliases {
		let (alias_room_id, _servers) = services
			.alias
			.resolve_alias(alias)
			.await
			.map_err(|e| err!(Request(BadAlias("Failed resolving alias \"{alias}\": {e}"))))?;

		if alias_room_id != room_id {
			return Err!(Request(BadAlias(
				"Room alias {alias} does not belong to room {room_id}"
			)));
		}
	}

	Ok(())
}

async fn validate_member(
	services: &Services,
	sender: &UserId,
	room_id: &RoomId,
	state_key: &str,
	json: &Raw<AnyStateEventContent>,
	suspended: bool,
) -> Result<Vetted> {
	let membership_content = json
		.deserialize_as_unchecked::<RoomMemberEventContent>()
		.map_err(|e| {
			err!(Request(BadJson(
				"Membership content must have a valid JSON body with at least a valid \
				 membership state: {e}"
			)))
		})?;

	let Ok(target_user) = UserId::parse(state_key) else {
		return Err!(Request(BadJson("Membership event has invalid or non-existent state key")));
	};

	if suspended
		&& (membership_content.membership != MembershipState::Leave || target_user != sender)
	{
		return Err!(Request(UserSuspended("Account is suspended.")));
	}

	if membership_content.membership == MembershipState::Leave && target_user == sender {
		check_notice_rejection(services, sender, room_id).await?;
	}

	if !matches!(membership_content.membership, MembershipState::Leave | MembershipState::Ban)
		&& services.metadata.is_banned(room_id).await
		&& !services.admin.user_is_admin(sender).await
	{
		return Err!(Request(Forbidden("This room is banned on this homeserver.")));
	}

	let invite = membership_content.membership == MembershipState::Invite;

	if invite {
		invite_check(services, sender, Some(room_id)).await?;
	}

	if invite
		&& services.globals.user_is_local(&target_user)
		&& services
			.users
			.invite_permission(sender, &target_user)
			.await
			.eq(&InvitePermission::Block)
	{
		return Err!(Request(InviteBlocked("{target_user} has blocked this invite.")));
	}

	// A remote invite is built without the timeline's member checks, so refuse it here.
	if membership_content
		.join_authorized_via_users_server
		.is_some()
		&& membership_content.membership != MembershipState::Join
	{
		return Err!(Request(BadJson(
			"join_authorised_via_users_server is only for member joins"
		)));
	}

	let antispam = &services.antispam;

	match membership_content.membership {
		| MembershipState::Invite =>
			antispam
				.user_may_invite(sender, &target_user, room_id)
				.map_ok(|()| Vetted::Settled)
				.await,
		| MembershipState::Join if target_user == sender =>
			antispam.may_join(sender, room_id).await,
		| _ => Ok(Vetted::Settled),
	}
}

#[cfg(test)]
mod tests {
	use ruma::user_id;
	use serde_json::{Value as JsonValue, from_str, from_value, json};

	use super::*;

	fn current_state(sender: &str, content: &JsonValue) -> PduEvent {
		from_value(json!({
			"type": "m.room.history_visibility",
			"content": content,
			"state_key": "",
			"event_id": "$event:example.com",
			"room_id": "!room:example.com",
			"sender": sender,
			"prev_events": [],
			"auth_events": [],
			"origin_server_ts": 1,
			"depth": 1,
			"hashes": { "sha256": "thishashcoversallfieldsincasethisisredacted" },
		}))
		.expect("valid pdu")
	}

	#[test]
	fn identical_state_content_is_duplicate() {
		let sender = user_id!("@alice:example.com");
		let current = current_state(
			sender.as_str(),
			&json!({ "history_visibility": "shared", "extra": true }),
		);

		let content = from_str::<CanonicalJsonObject>(
			r#"{ "extra": true, "history_visibility": "shared" }"#,
		)
		.expect("canonical content");

		assert!(
			is_duplicate_state(
				&StateEventType::RoomHistoryVisibility,
				sender,
				&content,
				&current,
			)
			.expect("comparison")
		);
	}

	#[test]
	fn changed_state_content_is_not_duplicate() {
		let sender = user_id!("@alice:example.com");
		let current = current_state(sender.as_str(), &json!({ "history_visibility": "shared" }));
		let content =
			from_str(r#"{ "history_visibility": "world_readable" }"#).expect("canonical content");

		assert!(
			!is_duplicate_state(
				&StateEventType::RoomHistoryVisibility,
				sender,
				&content,
				&current,
			)
			.expect("comparison")
		);
	}

	#[test]
	fn different_sender_is_not_duplicate() {
		let current =
			current_state("@alice:example.com", &json!({ "history_visibility": "shared" }));

		let content =
			from_str(r#"{ "history_visibility": "shared" }"#).expect("canonical content");

		assert!(
			!is_duplicate_state(
				&StateEventType::RoomHistoryVisibility,
				user_id!("@bob:example.com"),
				&content,
				&current,
			)
			.expect("comparison")
		);
	}

	#[test]
	fn member_state_is_not_duplicate() {
		let sender = user_id!("@alice:example.com");
		let current = current_state(sender.as_str(), &json!({ "membership": "join" }));
		let content = from_str(r#"{ "membership": "join" }"#).expect("canonical content");

		assert!(
			!is_duplicate_state(&StateEventType::RoomMember, sender, &content, &current)
				.expect("comparison")
		);
	}

	#[test]
	fn timestamped_state_is_not_eligible_for_dedup() {
		let event_type = StateEventType::RoomHistoryVisibility;
		let timestamp = MilliSecondsSinceUnixEpoch::now();

		assert!(state_dedup_eligible(&event_type, None));
		assert!(!state_dedup_eligible(&event_type, Some(&timestamp)));
	}
}
