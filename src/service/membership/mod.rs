mod auto_accept;
mod ban;
mod invite;
mod join;
mod kick;
mod knock;
mod leave;
mod route;
mod stripped_state;
#[cfg(test)]
mod test_utils;
mod unban;

use std::sync::Arc;

use async_trait::async_trait;
use loole::{Receiver, Sender, unbounded};
use ruma::{
	CanonicalJsonObject, CanonicalJsonValue, Int, OwnedEventId, OwnedServerName, RoomId,
	RoomVersionId, ServerName, UserId, events::room::member::MembershipState,
	room_version_rules::RoomVersionRules, signatures::Verified,
};
use serde_json::value::RawValue as RawJsonValue;
use tuwunel_core::{Err, Result, err, implement};
use tuwunel_matrix::pdu::{Pdu, check_local_size};

use self::auto_accept::Pending;
pub(crate) use self::invite::content_membership;
pub use self::{
	invite::RemoteInvite,
	join::{Join, is_reserved_join_key},
	stripped_state::{
		StrippedVerdict, dedup_stripped_state, enforce_stripped, into_client_stripped,
		v12_room_ids, without_member,
	},
};

/// A verified federation event bound to its room.
///
/// It carries the event ID, the parsed PDU, the stored form and how it verified.
type VerifiedPdu = (OwnedEventId, Pdu, CanonicalJsonObject, Verified);

/// What a make_join, make_knock or make_leave answer gives: the room version,
/// the checked template and the server that answered.
///
/// The version is optional except in a make_knock answer, which must name it.
type Answer<Version> = (Version, CanonicalJsonObject, OwnedServerName);

pub struct Service {
	services: Arc<crate::services::OnceServices>,
	queue: (Sender<Pending>, Receiver<Pending>),
}

#[async_trait]
impl crate::Service for Service {
	fn build(args: &crate::Args<'_>) -> Result<Arc<Self>> {
		Ok(Arc::new(Self {
			services: args.services.clone(),
			queue: unbounded(),
		}))
	}

	async fn worker(self: Arc<Self>) -> Result {
		self.accept_worker().await;

		Ok(())
	}

	async fn interrupt(&self) {
		let (sender, _) = &self.queue;

		if !sender.is_closed() {
			sender.close();
		}
	}

	fn name(&self) -> &str { crate::service::make_name(std::module_path!()) }
}

/// Whether a room this server is in holds a ban on the user.
///
/// A room we left can lift a ban without telling us, so its frozen state
/// answers for nothing here and the room itself refuses or admits the user. A
/// failed residency read keeps the state's answer.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip(self))]
pub async fn banned_from_resident_room(&self, user_id: &UserId, room_id: &RoomId) -> bool {
	let resident = self
		.services
		.state_cache
		.server_in_room_result(self.services.globals.server_name(), room_id)
		.await
		.unwrap_or(true);

	resident
		&& self
			.services
			.state_accessor
			.get_member(room_id, user_id)
			.await
			.is_ok_and(|content| content.membership == MembershipState::Ban)
}

/// Whether a join or knock has no remote server to go through.
///
/// An empty list and a list naming only this server both qualify.
#[implement(Service)]
fn no_remote_server(&self, servers: &[OwnedServerName]) -> bool {
	servers
		.iter()
		.all(|server| self.services.globals.server_is_ours(server))
}

/// Verifies a federation event and binds it to the room as a PDU.
///
/// Only signing keys already stored are used. The event comes back in the form
/// this server stores it, with its verification classification.
#[implement(Service)]
async fn verified_pdu(
	&self,
	room_id: &RoomId,
	room_version_id: &RoomVersionId,
	room_version_rules: &RoomVersionRules,
	pdu: &RawJsonValue,
) -> Result<VerifiedPdu> {
	let (event_id, value, verified) = self
		.services
		.server_keys
		.validate_and_add_event_id_no_fetch(pdu, room_version_id)
		.await?;

	let (pdu, value) =
		Pdu::from_measured_federation(room_id, &event_id, value, room_version_rules)
			.map_err(|error| err!("Invalid PDU {event_id}: {error}"))?;

	Ok((event_id, pdu, value, verified))
}

/// Completes a resident's membership template as this server's own event.
///
/// The template keeps its prev events, auth events and depth; this server sets
/// the content, origin, timestamp, room, sender, state key and type.
#[implement(Service)]
fn member_event(
	&self,
	mut template: CanonicalJsonObject,
	content: CanonicalJsonValue,
	origin_server_ts: Int,
	room_id: &RoomId,
	user_id: &UserId,
) -> CanonicalJsonObject {
	template.extend([
		("content".into(), content),
		("origin".into(), self.services.server.name.as_str().into()),
		("origin_server_ts".into(), origin_server_ts.into()),
		("room_id".into(), room_id.as_str().into()),
		("sender".into(), user_id.as_str().into()),
		("state_key".into(), user_id.as_str().into()),
		("type".into(), "m.room.member".into()),
	]);

	template
}

#[implement(Service)]
fn signed_event(
	&self,
	mut event: CanonicalJsonObject,
	room_version_id: &RoomVersionId,
) -> Result<(CanonicalJsonObject, OwnedEventId)> {
	let event_id = self
		.services
		.server_keys
		.gen_id_hash_and_sign_event(&mut event, room_version_id)?;

	check_local_size(&event, room_version_id)?;
	Ok((event, event_id))
}

/// Checks the template `origin` answered with, before its answer is accepted.
///
/// A refused template is then that server's failure, so the caller can try the
/// next one.
fn checked_answer<Version>(
	(room_version, template): (Version, &RawJsonValue),
	origin: &ServerName,
	room_id: &RoomId,
	user_id: &UserId,
	membership: &MembershipState,
) -> Result<Answer<Version>> {
	template_event(template, origin, room_id, user_id, membership)
		.map(|template| (room_version, template, origin.to_owned()))
}

/// Parses the make_join, make_knock or make_leave template `origin` answered
/// with.
///
/// The spec has a template discarded when it is not the user's `membership`
/// event in the room, so that one is refused. The template's `unsigned` is
/// dropped, so nothing the resident put there reaches the event this server
/// signs and stores.
fn template_event(
	template: &RawJsonValue,
	origin: &ServerName,
	room_id: &RoomId,
	user_id: &UserId,
	membership: &MembershipState,
) -> Result<CanonicalJsonObject> {
	let event = serde_json::from_str(template.get())
		.map(|mut event: CanonicalJsonObject| {
			event.remove("unsigned");
			event
		})
		.map_err(|e| {
			err!(BadServerResponse(
				"Invalid make_{membership} event json received from {origin}: {e:?}"
			))
		})?;

	if !is_member_event(&event, room_id, user_id, membership) {
		return Err!(BadServerResponse(
			"make_{membership} template from {origin} is not a {membership} event for {user_id} \
			 in {room_id}"
		));
	}

	Ok(event)
}

/// Whether the event sets the user's own membership in the room to
/// `membership`.
///
/// A field that is absent or not a string matches nothing.
#[must_use]
pub fn is_member_event(
	event: &CanonicalJsonObject,
	room_id: &RoomId,
	user_id: &UserId,
	membership: &MembershipState,
) -> bool {
	let user_id = user_id.as_str();
	let content = event
		.get("content")
		.and_then(CanonicalJsonValue::as_object);

	let holds = |object: &CanonicalJsonObject, key, expected| {
		object
			.get(key)
			.and_then(CanonicalJsonValue::as_str)
			.is_some_and(|value| value == expected)
	};

	holds(event, "type", "m.room.member")
		&& holds(event, "room_id", room_id.as_str())
		&& holds(event, "sender", user_id)
		&& holds(event, "state_key", user_id)
		&& content.is_some_and(|content| holds(content, "membership", membership.as_str()))
}

#[cfg(test)]
mod tests;
