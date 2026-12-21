#![cfg(test)]

use std::iter::once;

use serde_json::{Value, from_str, from_value, json, to_value, value::to_raw_value};
use tuwunel_core::{
	Err, Result,
	result::NotFound,
	ruma::{
		CanonicalJsonObject, RoomId, RoomVersionId, ServerName, UserId,
		events::{
			StateEventType,
			room::member::{MembershipState, RoomMemberEventContent},
		},
		signatures::{Ed25519KeyPair, Verified},
	},
};
use tuwunel_matrix::{
	event::gen_event_id,
	pdu::{PduBuilder, into_outgoing_federation},
	room_version::rules,
};
use tuwunel_service::Services;

use self::{
	client::{Client, register},
	exchange::transaction,
	federation::send_as,
	fixture::boot,
	origin::{Origin, origin},
	server_keys::signed_event,
	sign::sign,
};

mod client;
#[expect(dead_code)] // Only `send_as` is used here.
mod federation;
mod fixture;

#[expect(dead_code, clippy::unused_async)] // Only `transaction` is used; `accept` is dead.
#[path = "fixture/exchange.rs"]
mod exchange;

#[path = "fixture/origin.rs"]
mod origin;

#[path = "fixture/server_keys.rs"]
mod server_keys;

#[path = "fixture/sign.rs"]
mod sign;

#[expect(dead_code)] // The origin's stub needs neither the shared options nor a name.
#[path = "fixture/stub.rs"]
mod stub;

const TOKEN: &str = "third-party-invite-redaction-access-token";

/// A wrong content hash for each invite, so the event received is redacted.
const WRONG_HASH: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

const VERSION: RoomVersionId = RoomVersionId::V10;

/// Another server cannot invite into a room in a local member's name through
/// a third-party invite with a wrong content hash.
///
/// Redaction before room version 11 drops `third_party_invite`, so what is
/// authorised is a plain invite from the local member, which only this server
/// can vouch for. An origin pushes one such invite in the name of the room's
/// creator, then a second that this server has also signed, which stands. A
/// second origin's invite then checks that the validator using only stored
/// keys fetches none for the redacted form.
#[test]
fn unsigned_redacted_third_party_invite_is_refused() -> Result {
	boot("third-party-invite-redaction", origin::OPTIONS, exercise)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	let creator = register(services, "creator", TOKEN).await?;
	let client = Client { services, base, token: TOKEN };
	let room_id = client
		.create_room(&json!({ "preset": "private_chat", "room_version": VERSION }))
		.await?;

	over_send(services, base, &creator, &room_id).await?;
	with_stored_keys(services, &room_id).await
}

/// Pushes the two invites from an origin and checks what the room holds after
/// each.
///
/// The first shows the refusal; the second, that this server's own signature
/// still carries such an invite through.
#[tracing::instrument(level = "debug", skip_all)]
async fn over_send(
	services: &Services,
	base: &str,
	creator: &UserId,
	room_id: &RoomId,
) -> Result {
	let Origin { name, key, stub: _stub } = origin(services).await?;
	let redaction = rules(&VERSION)?.redaction;
	let refused = UserId::parse(format!("@mallory:{name}"))?;
	let event = third_party_invite(services, creator, room_id, &refused).await?;
	let event = signed_event(event, &name, &key, &redaction)?;
	let result = pushed(services, base, &name, &key, event).await?;

	assert!(result["error"].is_string(), "the unsigned invite has no error: {result}");

	let invited = services
		.state_cache
		.is_invited(&refused, room_id)
		.await;

	assert!(!invited, "the unsigned invite was accepted");

	let member = services
		.state_accessor
		.room_state_get_content::<RoomMemberEventContent>(
			room_id,
			&StateEventType::RoomMember,
			refused.as_str(),
		)
		.await;

	assert!(member.is_missing(), "the unsigned invitee has a membership: {member:?}");

	let accepted = UserId::parse(format!("@trent:{name}"))?;
	let ours = services.globals.server_name();
	let event = third_party_invite(services, creator, room_id, &accepted).await?;
	let event = signed_event(event, &name, &key, &redaction)?;
	let event = signed_event(event, ours, services.server_keys.keypair(), &redaction)?;
	let result = pushed(services, base, &name, &key, event).await?;

	assert_eq!(result, json!({}), "the signed invite was refused");

	let invited = services
		.state_cache
		.is_invited(&accepted, room_id)
		.await;

	assert!(invited, "the signed invite left no invite");

	Ok(())
}

/// Builds an invite of `invitee` from the room's creator and returns it in
/// federation form as a third-party invite with a wrong content hash.
///
/// This server's signature is dropped, so nothing from the sender's server
/// vouches for the invite until a caller signs it again.
#[tracing::instrument(level = "debug", skip_all)]
async fn third_party_invite(
	services: &Services,
	creator: &UserId,
	room_id: &RoomId,
	invitee: &UserId,
) -> Result<CanonicalJsonObject> {
	let content = RoomMemberEventContent::new(MembershipState::Invite);
	let builder = PduBuilder::state(invitee.as_str(), &content);
	let (_, built) = sign(services, creator, room_id, builder).await?;
	let event = to_value(into_outgoing_federation(built, &VERSION))?;

	Ok(from_value(altered(event, invitee))?)
}

fn altered(mut event: Value, invitee: &UserId) -> Value {
	event["content"]["third_party_invite"] = json!({
		"display_name": invitee.localpart(),
		"signed": { "mxid": invitee, "token": "token", "signatures": {} },
	});

	event["hashes"]["sha256"] = json!(WRONG_HASH);
	event["signatures"] = json!({});
	event
}

/// Pushes an event from the origin in a transaction and returns this server's
/// result for it.
///
/// The result is an empty object when the event was accepted and holds an
/// `error` when it was refused. A transaction refused as a whole fails instead.
#[tracing::instrument(level = "debug", skip_all)]
async fn pushed(
	services: &Services,
	base: &str,
	origin: &ServerName,
	key: &Ed25519KeyPair,
	event: CanonicalJsonObject,
) -> Result<Value> {
	let event_id = gen_event_id(&event, &VERSION)?;
	let request = transaction(origin.to_owned(), to_raw_value(&event)?);
	let (status, body) = send_as(services, base, origin, key, request).await?;

	if status != 200 {
		return Err!("the transaction was refused with {status}: {body}");
	}

	let results: Value = from_str(&body)?;

	Ok(results["pdus"][event_id.as_str()].clone())
}

/// Validates an invite from a second origin's user with stored keys only,
/// before and after the batch acquisition a join or knock runs first.
///
/// Nothing has fetched that origin's key at the first attempt, so the
/// redacted form's signature must go unverified rather than fetch the key its
/// stub would serve.
#[tracing::instrument(level = "debug", skip_all)]
async fn with_stored_keys(services: &Services, room_id: &RoomId) -> Result {
	let Origin { name, key, stub: _stub } = origin(services).await?;
	let redaction = rules(&VERSION)?.redaction;
	let sender = UserId::parse(format!("@oscar:{name}"))?;
	let invitee = UserId::parse(format!("@carol:{name}"))?;
	let event = remote_invite(room_id, &sender, &invitee)?;
	let event = to_raw_value(&signed_event(event, &name, &key, &redaction)?)?;
	let validated = services
		.server_keys
		.validate_and_add_event_id_no_fetch(&event, &VERSION)
		.await;

	assert!(validated.is_err(), "the origin's key was fetched: {validated:?}");

	services
		.server_keys
		.acquire_events_pubkeys(once(&event))
		.await;

	let (_, _, verified) = services
		.server_keys
		.validate_and_add_event_id_no_fetch(&event, &VERSION)
		.await?;

	assert_eq!(verified, Verified::Signatures, "the origin's acquired key");

	Ok(())
}

/// A third-party invite of `invitee` from `sender`, with a wrong content hash
/// and no signatures.
///
/// It is never pushed, so only its signatures and hash matter.
fn remote_invite(
	room_id: &RoomId,
	sender: &UserId,
	invitee: &UserId,
) -> Result<CanonicalJsonObject> {
	let event = json!({
		"type": "m.room.member",
		"state_key": invitee,
		"sender": sender,
		"room_id": room_id,
		"content": { "membership": "invite" },
		"origin_server_ts": 1,
		"depth": 1,
		"prev_events": [],
		"auth_events": [],
		"hashes": {},
	});

	Ok(from_value(altered(event, invitee))?)
}
