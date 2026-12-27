use axum::extract::State;
use futures::future::{join, try_join3};
use ruma::{
	EventId, OwnedEventId, RoomId, UserId,
	api::client::message::{
		send_message_event,
		send_message_event::v3::{
			Request as SendMessageRequest, Response as SendMessageResponse,
		},
	},
	events::{
		AnyMessageLikeEventContent, MessageLikeEventType, reaction::ReactionEventContent,
		room::encrypted::Relation,
	},
	serde::Raw,
};
use serde::Deserialize;
use serde_json::from_str;
use tuwunel_core::{Err, Result, debug_warn, err, result::NotFound, warn};
use tuwunel_matrix::{
	Event, PduEvent,
	event::{RedactionTarget, check_message_content},
	pdu::PduBuilder,
};
use tuwunel_service::{
	Services,
	rooms::timeline::Message,
	transaction_ids::{RoomScope, RoomTxn},
};

use crate::{
	Ruma,
	utils::{is_self_redaction, requested_sticky, txnid_event_id, txnid_unsigned},
};

const CREATE_TYPE: &str = "m.room.create";

#[derive(Deserialize)]
struct ExtractRelatesTo {
	#[serde(rename = "m.relates_to")]
	relates_to: Relation,
}

/// The sender's policy verdict on a message event it admits.
///
/// An admission through the admin channel is provisional: the room's
/// membership can change before the room lock is taken, so the content check
/// confirms it again under that lock.
#[derive(Default)]
pub(crate) struct Policy {
	/// The redaction's target, lifted for the top-level `redacts` field.
	pub(crate) redacts: Option<OwnedEventId>,

	/// Whether a suspended sender passed only as a message to the server's
	/// admins.
	pub(crate) admin_channel: bool,
}

/// # `PUT /_matrix/client/v3/rooms/{roomId}/send/{eventType}/{txnId}`
///
/// Send a message event into the room.
///
/// - Is a NOOP if the txn id was already used before and returns the same event
///   id again
/// - The content has to be valid canonical json, and a message's has to hold a
///   `msgtype` and a `body` string
/// - Tries to send the event into the room, auth rules will determine if it is
///   allowed
pub(crate) async fn send_message_event_route(
	State(services): State<crate::State>,
	body: Ruma<send_message_event::v3::Request>,
) -> Result<send_message_event::v3::Response> {
	let sender_user = body.sender_user();
	let sender_device = body.sender_device.as_deref();
	let appservice_info = body.appservice_info.as_ref();
	let policy = check_send_policy(
		&services,
		sender_user,
		&body.room_id,
		&body.event_type,
		&body.body.body,
	)
	.await;

	let send_lock = services.timeline.lock_send(&body.room_id).await;
	let state_lock = services.state.mutex.lock(&body.room_id).await;
	let event_type = body.event_type.to_cow_str();
	let txn = RoomTxn {
		user_id: sender_user,
		device_id: sender_device,
		txn_id: &body.txn_id,
		room_id: &body.room_id,
	};

	let checks = confirm_policy(&services, sender_user, &body.body, policy);

	// A verified retry takes precedence over a suspension or a duplicate reaction.
	let (existing_txnid, checked) =
		join(check_existing_txnid(&services, txn, &event_type), checks).await;

	if let Some(existing_txnid) = existing_txnid? {
		return Ok(existing_txnid);
	}

	let Policy { redacts, admin_channel } = checked?;
	let duration = body
		.stable_sticky_duration_ms
		.or(body.sticky_duration_ms);

	let sticky = requested_sticky(duration)?;
	let content = from_str(body.body.body.json().get())
		.map_err(|e| err!(Request(BadJson("Invalid JSON body: {e}"))))?;

	let pdu = PduBuilder {
		event_type: body.event_type.clone().into(),
		content,
		unsigned: txnid_unsigned(&body.txn_id, sender_device).into(),
		timestamp: appservice_info.and(body.timestamp),
		redacts,
		sticky,
		..Default::default()
	};

	let message = Message {
		pdu_builder: pdu,
		txn,
		scope: RoomScope::Send(&event_type),
		admin_channel,
	};

	let event_id = services
		.timeline
		.build_and_append_message(message, state_lock, &send_lock)
		.await?;

	drop(send_lock);

	Ok(SendMessageResponse { event_id })
}

/// Applies the sender's policy for sending a message event, before the room
/// lock.
///
/// Refuses encrypted events when encryption is disabled, local redactions
/// when the server disables them, and a suspended sender's events other than
/// self-redactions and messages to the server's admins. Returns the target of
/// a redaction for the top-level `redacts` field, and whether the event passed
/// only as a message to the server's admins.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn check_send_policy(
	services: &Services,
	sender_user: &UserId,
	room_id: &RoomId,
	event_type: &MessageLikeEventType,
	content: &Raw<AnyMessageLikeEventContent>,
) -> Result<Policy> {
	// Forbid m.room.encrypted if encryption is disabled
	if *event_type == MessageLikeEventType::RoomEncrypted && !services.config.encryption.allow {
		return Err!(Request(Forbidden("Encryption has been disabled")));
	}

	// MSC4169: clients sending m.room.redaction via /send put `redacts` in
	// `content`. Pre-v11 auth rules read it from the top level; lift it so
	// `redacts_id(...)` resolves regardless of room version. Mirrors the
	// /redact handler.
	let redaction_content = || {
		content
			.deserialize_as_unchecked::<RedactionTarget>()
			.inspect_err(|_| {
				debug_warn!(
					%sender_user,
					event = %content.json(),
					"Client sent invalid redaction event"
				);
			})
			.ok()
	};

	let redacts_id = event_type
		.eq(&MessageLikeEventType::RoomRedaction)
		.then(redaction_content)
		.flatten()
		.and_then(|content| content.redacts);

	if *event_type == MessageLikeEventType::RoomRedaction
		&& services.config.rooms.redaction.disable_local
		&& !services.admin.user_is_admin(sender_user).await
	{
		warn!(
			%sender_user,
			?redacts_id,
			"Local redactions are disabled, non-admin user attempted to redact an event"
		);

		return Err!(Request(Forbidden("Redactions are disabled on this server.")));
	}

	let admin_channel = services.users.is_suspended(sender_user).await
		&& check_suspended_send(
			services,
			sender_user,
			room_id,
			event_type,
			redacts_id.as_deref(),
		)
		.await?;

	Ok(Policy { redacts: redacts_id, admin_channel })
}

/// Applies MSC3823 to a suspended sender's message event, returning whether it
/// passed as a message to the server's admins.
///
/// A redaction passes only for the sender's own event. Any other event passes
/// only into a room the sender shares with this server's admins alone, the
/// channel the spec recommends keeping open.
async fn check_suspended_send(
	services: &Services,
	sender_user: &UserId,
	room_id: &RoomId,
	event_type: &MessageLikeEventType,
	redacts_id: Option<&EventId>,
) -> Result<bool> {
	let is_redaction = *event_type == MessageLikeEventType::RoomRedaction;

	match redacts_id {
		| _ if !is_redaction
			&& services
				.admin
				.is_admin_channel(sender_user, room_id)
				.await =>
			Ok(true),
		| _ if !is_redaction =>
			Err!(Request(UserSuspended("Cannot send non-redaction events while suspended."))),
		| Some(redacts_id) if is_self_redaction(services, sender_user, redacts_id).await =>
			Ok(false),
		| _ => Err!(Request(UserSuspended("Can only redact own events while suspended."))),
	}
}

/// Returns the policy verdict once the content also passes, under the room lock.
///
/// A refusal by the policy comes back as it is, so the caller can answer a retry
/// first.
async fn confirm_policy(
	services: &Services,
	sender_user: &UserId,
	request: &SendMessageRequest,
	policy: Result<Policy>,
) -> Result<Policy> {
	let SendMessageRequest { room_id, event_type, body, .. } = request;
	let policy = policy?;
	let admin_channel = policy.admin_channel;

	check_send_content(services, sender_user, room_id, event_type, body, admin_channel)
		.await
		.map(|()| policy)
}

/// Applies the room's content rules for sending a message event, under the
/// room lock.
///
/// Refuses a message without its required text, a create event, a duplicate reaction, a call invite in a public room, a thread
/// rooted at an event that itself carries a relation, and a suspended sender's
/// message to the server's admins once the room no longer qualifies.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn check_send_content(
	services: &Services,
	sender_user: &UserId,
	room_id: &RoomId,
	event_type: &MessageLikeEventType,
	content: &Raw<AnyMessageLikeEventContent>,
	admin_channel: bool,
) -> Result {
	if *event_type == MessageLikeEventType::RoomMessage {
		check_message_content(content.json())?;
	}

	if event_type.to_cow_str() == CREATE_TYPE {
		return Err!(Request(BadJson("A room's create event cannot be sent as a message.")));
	}

	check_admin_channel(services, admin_channel, sender_user, room_id).await?;

	try_join3(
		check_duplicate_reaction(services, event_type, sender_user, content),
		check_public_call_invite(services, event_type, room_id),
		check_nested_thread(services, content),
	)
	.await
	.map(|((), (), ())| ())
}

async fn check_public_call_invite(
	services: &Services,
	event_type: &MessageLikeEventType,
	room_id: &RoomId,
) -> Result {
	if *event_type != MessageLikeEventType::CallInvite {
		return Ok(());
	}

	if !services.directory.is_public_room(room_id).await {
		return Ok(());
	}

	Err!(Request(Forbidden("Room call invites are not allowed in public rooms")))
}

// Forbid duplicate reactions
async fn check_duplicate_reaction(
	services: &Services,
	event_type: &MessageLikeEventType,
	sender_user: &UserId,
	body: &Raw<AnyMessageLikeEventContent>,
) -> Result {
	if *event_type != MessageLikeEventType::Reaction {
		return Ok(());
	}

	let Ok(content) = body.deserialize_as_unchecked::<ReactionEventContent>() else {
		return Ok(());
	};

	if !services
		.pdu_metadata
		.event_has_relation(
			&content.relates_to.event_id,
			Some(sender_user),
			None,
			Some(&content.relates_to.key),
		)
		.await
	{
		return Ok(());
	}

	Err!(Request(DuplicateAnnotation("Duplicate reactions are not allowed.")))
}

// MSC3440/Matrix 1.4: a thread may not target an event whose `m.relates_to`
// names a rel_type or cannot be read; the spec assigns this 400 M_UNKNOWN.
async fn check_nested_thread(
	services: &Services,
	body: &Raw<AnyMessageLikeEventContent>,
) -> Result {
	let Ok(ExtractRelatesTo { relates_to: Relation::Thread(thread) }) =
		body.deserialize_as_unchecked()
	else {
		return Ok(());
	};

	let Ok(root) = services.timeline.get_pdu(&thread.event_id).await else {
		return Ok(());
	};

	if !root.is_relation_child() {
		return Ok(());
	}

	Err!(Request(Unknown("Cannot start threads from an event with a relation.")))
}

// MSC3823: the room's membership can change between the sender's policy and the
// room lock, so a message admitted to the server's admins is confirmed under it.
#[tracing::instrument(level = "debug", skip_all)]
async fn check_admin_channel(
	services: &Services,
	admitted: bool,
	sender_user: &UserId,
	room_id: &RoomId,
) -> Result {
	if !admitted
		|| services
			.admin
			.is_admin_channel(sender_user, room_id)
			.await
	{
		return Ok(());
	}

	Err!(Request(UserSuspended("Cannot send non-redaction events while suspended.")))
}

/// Check if this is a new transaction id.
///
/// Returns Some when the transaction id exists and the send must then be
/// terminated by returning the contained result.
async fn check_existing_txnid(
	services: &Services,
	txn: RoomTxn<'_>,
	event_type: &str,
) -> Result<Option<SendMessageResponse>> {
	let scope = RoomScope::Send(event_type);
	let response = services
		.transaction_ids
		.existing_room_txnid(txn, scope)
		.await;

	if let Some(response) = response.optional()? {
		return txnid_response(&response).map(Some);
	}

	let response = services
		.transaction_ids
		.existing_txnid(txn.user_id, txn.device_id, txn.txn_id)
		.await;

	let Some(response) = response.optional()? else {
		return Ok(None);
	};

	let Some(response) = legacy_txnid_response(&response)? else {
		return Ok(None);
	};

	let event_id = &response.event_id;
	let Some(pdu) = services
		.timeline
		.get_non_outlier_pdu(event_id)
		.await
		.optional()?
	else {
		return Ok(None);
	};

	if !legacy_txnid_matches(&pdu, txn.room_id, event_type, txn.user_id) {
		return Ok(None);
	}

	services
		.transaction_ids
		.add_room_txnid(txn, scope, event_id.as_bytes());

	Ok(Some(response))
}

fn txnid_response(response: &[u8]) -> Result<SendMessageResponse> {
	txnid_event_id(response).map(SendMessageResponse::new)
}

fn legacy_txnid_response(response: &[u8]) -> Result<Option<SendMessageResponse>> {
	if response.is_empty() {
		return Ok(None);
	}

	txnid_response(response).map(Some)
}

fn legacy_txnid_matches(
	pdu: &PduEvent,
	room_id: &RoomId,
	event_type: &str,
	sender_user: &UserId,
) -> bool {
	pdu.room_id == room_id && pdu.kind.to_cow_str() == event_type && pdu.sender == sender_user
}

#[cfg(test)]
mod tests {
	use ruma::{event_id, room_id, user_id};
	use serde_json::json;

	use super::{PduEvent, legacy_txnid_matches, legacy_txnid_response};

	#[test]
	fn legacy_response_requires_a_valid_nonempty_event_id() {
		assert!(
			legacy_txnid_response(b"")
				.expect("empty marker is valid")
				.is_none()
		);

		legacy_txnid_response(b"not an event ID").expect_err("invalid event ID");
		legacy_txnid_response(&[0xFF]).expect_err("invalid UTF-8");

		let response = legacy_txnid_response(b"$event:example.com")
			.expect("valid event ID")
			.expect("nonempty response");

		assert_eq!(response.event_id, event_id!("$event:example.com"));
	}

	#[test]
	fn legacy_response_requires_matching_provenance() {
		let pdu = pdu();
		assert!(legacy_txnid_matches(
			&pdu,
			room_id!("!room:example.com"),
			"m.room.message",
			user_id!("@alice:example.com"),
		));

		assert!(!legacy_txnid_matches(
			&pdu,
			room_id!("!other:example.com"),
			"m.room.message",
			user_id!("@alice:example.com"),
		));

		assert!(!legacy_txnid_matches(
			&pdu,
			room_id!("!room:example.com"),
			"m.room.encrypted",
			user_id!("@alice:example.com"),
		));

		assert!(!legacy_txnid_matches(
			&pdu,
			room_id!("!room:example.com"),
			"m.room.message",
			user_id!("@bob:example.com"),
		));
	}

	fn pdu() -> PduEvent {
		serde_json::from_value(json!({
			"type": "m.room.message",
			"content": {},
			"event_id": "$event:example.com",
			"room_id": "!room:example.com",
			"sender": "@alice:example.com",
			"prev_events": ["$prev:example.com"],
			"auth_events": ["$auth:example.com"],
			"origin_server_ts": 1,
			"depth": 1,
			"hashes": { "sha256": "thishashcoversallfieldsincasethisisredacted" },
		}))
		.expect("valid PDU")
	}
}
