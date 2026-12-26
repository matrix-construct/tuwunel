//! Event-ID derivation and federation signature verification.
//!
//! Verification resolves required signing keys through the server-key service
//! and applies room-version signature rules. The local-keys validator returns
//! an event in the form this server stores it, redacted when its content hash
//! does not match.

use ruma::{
	CanonicalJsonObject, CanonicalJsonValue, EventId, OwnedEventId, RoomVersionId,
	canonical_json::redact,
	room_version_rules::RoomVersionRules,
	signatures::{Verified, required_server_signatures_to_verify_event, verify_event},
};
use serde_json::value::RawValue as RawJsonValue;
use tuwunel_core::{Result, err, implement};
use tuwunel_matrix::{event::gen_event_id_canonical_json, pdu::check_size, room_version::rules};

use super::PubKeyMap;

/// An event's derived ID, its stored form, and how it verified.
///
/// The stored form of a [`Verified::Signatures`] event is its redaction.
type Validated = (OwnedEventId, CanonicalJsonObject, Verified);

/// Where verification takes the keys an event is signed with.
///
/// The validator using only stored keys runs after its callers tried to acquire
/// every key their events are signed with, in one batch. A key still missing
/// there is not fetched again for each event signed with it.
#[derive(Clone, Copy)]
enum Keys {
	/// Loaded from local storage, or fetched for a server when none of the keys
	/// it signed with is held.
	Fetched,

	/// Loaded from local storage only; a signature by an absent key is skipped.
	Stored,
}

/// Derives and checks an event using only keys already in local storage.
///
/// A signature by a key not held here is skipped, so every server whose
/// signature the event needs must also have signed it with a key that is held.
/// A hash-failing event must satisfy this in its redacted form too (see
/// [`Self::verify_event`]). The stored form drops the sender's `unsigned` data
/// and is redacted when the content hash does not match, as for any other
/// received event; newer room versions then receive the derived `event_id`.
#[implement(super::Service)]
pub async fn validate_and_add_event_id_no_fetch(
	&self,
	pdu: &RawJsonValue,
	room_version_id: &RoomVersionId,
) -> Result<Validated> {
	let (event_id, value) = gen_event_id_canonical_json(pdu, room_version_id)?;
	check_size(&value)?;
	let room_version_rules = rules(room_version_id)?;

	let verified = self
		.verify_event_with(&value, &room_version_rules, Keys::Stored)
		.await
		.map_err(|error| {
			err!(BadServerResponse(debug_error!(%event_id, ?error, "Event failed verification")))
		})?;

	stored_form(value, &event_id, &verified, &room_version_rules)
		.map(|value| (event_id, value, verified))
}

/// Verifies an event and returns ruma's verification classification.
///
/// Required keys are loaded or fetched through [`Self::get_event_keys`], and a
/// signature by a key that is not found is skipped. When no room version is
/// supplied, version 11 rules are used. Callers must inspect
/// [`Verified`] to distinguish complete verification from signatures only; a
/// [`Verified::Signatures`] event is redacted before use, and its signatures
/// are checked for that redacted form too.
#[implement(super::Service)]
pub async fn verify_event(
	&self,
	event: &CanonicalJsonObject,
	room_version_id: Option<&RoomVersionId>,
) -> Result<Verified> {
	let room_version_id = room_version_id.unwrap_or(&RoomVersionId::V11);
	let room_version_rules = rules(room_version_id)?;

	self.verify_event_with(event, &room_version_rules, Keys::Fetched)
		.await
}

/// Verifies an event as [`Self::verify_event`] does, using only keys already in
/// local storage.
///
/// When a server whose signature is needed signed with no key held here, the
/// error names that server and says nothing against the event.
#[implement(super::Service)]
#[tracing::instrument(level = "trace", skip_all)]
pub async fn verify_event_no_fetch(
	&self,
	event: &CanonicalJsonObject,
	room_version_id: &RoomVersionId,
) -> Result<Verified> {
	let room_version_rules = rules(room_version_id)?;

	self.verify_event_with(event, &room_version_rules, Keys::Stored)
		.await
}

#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip_all)]
async fn verify_event_with(
	&self,
	event: &CanonicalJsonObject,
	room_version_rules: &RoomVersionRules,
	keys: Keys,
) -> Result<Verified> {
	let event_keys = self
		.event_keys(event, room_version_rules, keys)
		.await?;

	let verified = verify_event(&event_keys, event, room_version_rules)?;

	if verified == Verified::Signatures {
		self.verify_redacted_form(event, room_version_rules, keys)
			.await?;
	}

	Ok(verified)
}

#[implement(super::Service)]
async fn event_keys(
	&self,
	event: &CanonicalJsonObject,
	room_version_rules: &RoomVersionRules,
	keys: Keys,
) -> Result<PubKeyMap> {
	match keys {
		| Keys::Fetched =>
			self.get_event_keys(event, room_version_rules)
				.await,
		| Keys::Stored =>
			self.stored_event_keys(event, room_version_rules)
				.await,
	}
}

/// Verifies the signatures a hash-failing event needs in its redacted form.
///
/// Such an event is stored and authorised redacted, but the servers whose
/// signatures it needs were chosen from the received form. Redaction can remove
/// what exempted that form from a server's signature: before room version 11 it
/// drops a third-party invite's `third_party_invite`, leaving a plain invite
/// that its sender's server must have signed. `keys` says whether a key that
/// form needs may be fetched.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip_all)]
async fn verify_redacted_form(
	&self,
	event: &CanonicalJsonObject,
	room_version_rules: &RoomVersionRules,
	keys: Keys,
) -> Result {
	let rules = &room_version_rules.signatures;
	let redaction = &room_version_rules.redaction;
	let received = required_server_signatures_to_verify_event(event, rules)?;
	let redacted = redact(event.clone(), redaction, None).map_err(|error| {
		err!(BadServerResponse(debug_error!(%error, "Event could not be redacted")))
	})?;

	if required_server_signatures_to_verify_event(&redacted, rules)?.is_subset(&received) {
		return Ok(());
	}

	let event_keys = self
		.event_keys(&redacted, room_version_rules, keys)
		.await?;

	verify_event(&event_keys, &redacted, room_version_rules)?;

	Ok(())
}

/// Verifies signatures on a canonical JSON object.
///
/// Unlike [`Self::verify_event`], this does not verify an event content hash.
/// Version 11 signature rules are used when no room version is supplied.
#[implement(super::Service)]
pub async fn verify_json(
	&self,
	event: &CanonicalJsonObject,
	room_version_id: Option<&RoomVersionId>,
) -> Result {
	let room_version_id = room_version_id.unwrap_or(&RoomVersionId::V11);
	let room_version_rules = rules(room_version_id)?;

	let event_keys = self
		.get_event_keys(event, &room_version_rules)
		.await?;

	ruma::signatures::verify_json(&event_keys, event).map_err(Into::into)
}

/// Builds the stored form of a verified event from the received one.
///
/// The event ID was derived from the received form, so nothing done here can
/// change it.
fn stored_form(
	mut value: CanonicalJsonObject,
	event_id: &EventId,
	verified: &Verified,
	room_version_rules: &RoomVersionRules,
) -> Result<CanonicalJsonObject> {
	value.remove("unsigned");

	if *verified == Verified::Signatures {
		value = redact(value, &room_version_rules.redaction, None).map_err(|error| {
			err!(BadServerResponse(
				debug_error!(%event_id, %error, "Event could not be redacted")
			))
		})?;
	}

	// For v3+ rooms we add the event_id, but for v1/v2 rooms it's already present.
	if !room_version_rules.event_format.require_event_id {
		value.insert("event_id".into(), CanonicalJsonValue::String(event_id.as_str().into()));
	}

	Ok(value)
}
