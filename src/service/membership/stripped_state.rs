use std::{
	borrow::Cow,
	collections::{HashMap, hash_map::Entry},
	pin::pin,
	time::Duration,
};

use futures::StreamExt;
use ruma::{
	CanonicalJsonObject, CanonicalJsonValue, OwnedRoomId, RoomId, RoomVersionId, UserId,
	api::federation::membership::RawStrippedState,
	events::{AnyStrippedStateEvent, StateEventType, StateKey},
	room_version_rules::{RoomIdFormatVersion, RoomVersionRules},
	serde::{JsonObject, Raw},
	signatures::VerificationError,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value as JsonValue, value::RawValue as RawJsonValue};
use tuwunel_core::{
	Error, Result, implement,
	utils::{
		BoolExt, ReadyExt,
		future::{OptionFutureExt, within},
		json::raw_as,
		stream::IterStream,
	},
};
use tuwunel_matrix::{
	Event, PduEvent, event::gen_event_id, pdu::Pdu, room_version::rules as room_version_rules,
};

use super::Service;

/// How long fetching the signing keys of an invite's state events may take, for
/// all of them together.
const ENTRIES_LIMIT: Duration = Duration::from_secs(10);

/// The `(type, state_key)` pair naming one cell of a room's state.
type StateCell = (StateEventType, StateKey);

/// The chosen entry per cell, and the entries chosen so far in array order.
type Accumulator = (HashMap<StateCell, usize>, Vec<RawStrippedState>);

/// The cell an entry names, borrowed where its JSON needs no unescaping.
#[derive(Deserialize)]
struct Cell<'a> {
	#[serde(rename = "type", borrow)]
	kind: Cow<'a, str>,

	#[serde(borrow)]
	state_key: Cow<'a, str>,
}

#[derive(Deserialize)]
struct Placed<'a> {
	#[serde(borrow)]
	room_id: Cow<'a, str>,
}

/// The four keys a client's stripped state event carries, read out of a legacy
/// entry as the client schema types them.
///
/// The strings borrow where their JSON needs no unescaping, and `content` stays
/// raw, copied byte for byte once [`Pruned::in_schema`] has seen an object.
#[derive(Deserialize, Serialize)]
struct Pruned<'a> {
	#[serde(borrow)]
	content: &'a RawJsonValue,

	#[serde(borrow)]
	sender: Cow<'a, str>,

	#[serde(borrow)]
	state_key: Cow<'a, str>,

	#[serde(rename = "type", borrow)]
	kind: Cow<'a, str>,
}

/// MSC4311 verdict on the events carried in federated stripped state.
///
/// The create event has one of its own, and the other entries of an invite share
/// one, that of the first to fail. Only the create event can be missing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StrippedVerdict {
	/// Every event judged is a full PDU bound to the room, whose signatures hold or
	/// could not be checked for want of a key held here.
	Valid,

	/// No `m.room.create` event that clients can be served was present.
	Missing,

	/// An event was present only in the legacy stripped form, or not in the room
	/// version's format.
	NotPdu,

	/// A PDU was present but does not bind to the room.
	WrongRoom,

	/// A PDU was present but its signatures failed the check.
	BadSignature,
}

/// Whether a non-`Valid` verdict warrants rejecting an invite or dropping a
/// create event from knock state, given the room version and operator policy.
///
/// The policy refuses every fault. Without it a room version whose IDs are create
/// events still refuses a missing create event and an event of another room.
#[must_use]
pub fn enforce_stripped(verdict: StrippedVerdict, v12_room_ids: bool, enforce: bool) -> bool {
	use StrippedVerdict::*;

	match verdict {
		| Valid => false,
		// A v12+ room's stripped state must carry a create event, and a full PDU
		// must bind to this room, even during the migration window (MSC4311).
		| Missing | WrongRoom => v12_room_ids || enforce,
		| NotPdu | BadSignature => enforce,
	}
}

/// Whether the room version derives room ids from the create event hash
/// (MSC4291, room version 12 and above), which changes how a create event
/// binds to its room.
#[must_use]
pub fn v12_room_ids(room_version: &RoomVersionId) -> bool {
	room_version
		.rules()
		.is_some_and(|rules| matches!(rules.room_id_format, RoomIdFormatVersion::V2))
}

/// Collapse a federated stripped-state array to one entry per state cell.
///
/// The array is state, so two entries sharing a cell are already malformed, and
/// which one a consumer obeys is otherwise decided by its own pick strategy
/// against an ordering the spec never gives.
///
/// A cell's first full PDU wins, and only a cell holding no PDU keeps its first
/// legacy entry. An entry naming no readable cell, missing either half, drops:
/// it addresses no state, and reading a missing `state_key` as the empty one
/// would let a non-state event occupy a real cell and displace it.
#[must_use]
pub fn dedup_stripped_state(state: Vec<RawStrippedState>) -> Vec<RawStrippedState> {
	let (_, kept) = state
		.into_iter()
		.filter_map(|entry| state_cell(&entry).map(|cell| (cell, entry)))
		.fold(Accumulator::default(), |(mut chosen, mut kept), (cell, entry)| {
			match chosen.entry(cell) {
				| Entry::Vacant(vacant) => {
					vacant.insert(kept.len());
					kept.push(entry);
				},
				| Entry::Occupied(occupied) => {
					let held = &mut kept[*occupied.get()];

					if is_legacy(held) && !is_legacy(&entry) {
						*held = entry;
					}
				},
			}

			(chosen, kept)
		});

	kept
}

/// Drop the entries occupying a user's membership cell.
///
/// The invite route appends its own copy of that event, whose sender the origin
/// check bound to the sending server, so a copy the sending server chose is
/// never the one to serve.
pub fn without_member(
	state: Vec<RawStrippedState>,
	user_id: &UserId,
) -> impl Iterator<Item = RawStrippedState> {
	state
		.into_iter()
		.filter(move |entry| !occupies_cell(entry, &StateEventType::RoomMember, user_id.as_str()))
}

fn state_cell(state: &RawStrippedState) -> Option<StateCell> {
	cell(state).map(|cell| (cell.kind.as_ref().into(), cell.state_key.as_ref().into()))
}

pub(super) fn occupies_cell(
	state: &RawStrippedState,
	kind: &StateEventType,
	state_key: &str,
) -> bool {
	cell(state).is_some_and(|cell| {
		cell.state_key == state_key && StateEventType::from(cell.kind.as_ref()) == *kind
	})
}

/// The cell an entry names, borrowed out of the entry's own JSON.
///
/// Borrowing keeps a sender-supplied array off the heap for the comparisons
/// that only need to read a cell. [`state_cell`] pays for an owned copy, which
/// only the dedup map needs.
fn cell(state: &RawStrippedState) -> Option<Cell<'_>> {
	serde_json::from_str(entry_json(state)).ok()
}

#[expect(
	deprecated,
	reason = "Matrix 1.16 still permits receiving the legacy stripped variant for backwards \
	          compatibility."
)]
fn entry_json(state: &RawStrippedState) -> &str {
	match state {
		| RawStrippedState::Stripped(raw) => raw.json().get(),
		| RawStrippedState::Pdu(raw) => raw.get(),
	}
}

#[expect(
	deprecated,
	reason = "Matrix 1.16 still permits receiving the legacy stripped variant for backwards \
	          compatibility."
)]
fn is_legacy(state: &RawStrippedState) -> bool { matches!(state, RawStrippedState::Stripped(_)) }

/// Down-convert a federation stripped-state entry to the 4-field client shape,
/// reducing a full PDU to content, sender, optional state_key, and type, and
/// pruning a legacy entry to the same four keys.
///
/// Both forms require a `content` object. A full PDU's content must decode
/// as canonical JSON before formatting, and it names other events by ID alone.
/// A legacy entry also requires a user ID as `sender` and strings for
/// `state_key` and `type`.
#[expect(
	deprecated,
	reason = "Matrix 1.16 still permits receiving the legacy stripped variant for backwards \
	          compatibility."
)]
#[must_use]
pub fn into_client_stripped(
	room_id: &RoomId,
	state: &RawStrippedState,
) -> Option<Raw<AnyStrippedStateEvent>> {
	match state {
		// Matrix 1.16: never pass federation's stripped state to clients unpruned.
		| RawStrippedState::Stripped(raw) => serde_json::from_str(raw.json().get())
			.ok()
			.filter(Pruned::in_schema)
			.and_then(|pruned| raw_as(&pruned).ok()),
		| RawStrippedState::Pdu(raw) => {
			let mut event: JsonObject = serde_json::from_str(raw.get())
				.ok()
				.filter(|event| !names_others_in_pairs(event))?;

			// PduEvent requires event_id and room_id; a v12 create PDU federates
			// with neither, and to_format() drops both from the stripped shape.
			event.insert("event_id".into(), "$placeholder".into());
			event
				.entry("room_id")
				.or_insert_with(|| room_id.as_str().into());

			let pdu: PduEvent = serde_json::from_value(event.into()).ok()?;

			pdu.content.deserialize().ok()?;
			Some(pdu.to_format())
		},
	}
}

/// Whether an event names another with its hashes, as room versions 1 and 2 do.
///
/// `PduEvent` reads that form in any room version, and neither of those two is
/// supported here.
fn names_others_in_pairs(event: &JsonObject) -> bool {
	["prev_events", "auth_events"]
		.into_iter()
		.filter_map(|field| event.get(field)?.as_array())
		.flatten()
		.any(JsonValue::is_array)
}

impl Pruned<'_> {
	fn in_schema(&self) -> bool {
		self.content.get().starts_with('{') && <&UserId>::try_from(self.sender.as_ref()).is_ok()
	}
}

/// Validate the `m.room.create` event in a federated invite's or knock's
/// stripped state against the stated room (MSC4311).
///
/// Decision-free: callers map the verdict to their own reject-or-warn policy.
/// A create counts only if [`into_client_stripped`] can serve it, so the verdict
/// judges the create the invitee is shown. A legacy create must also be
/// canonical JSON, as any create from room version 6 on is. Any other reads as
/// [`StrippedVerdict::Missing`].
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all, fields(%room_id))]
pub async fn validate_stripped_create(
	&self,
	state: &[RawStrippedState],
	room_id: &RoomId,
	room_version_id: &RoomVersionId,
) -> Result<StrippedVerdict> {
	let create = state.iter().find_map(|event| match event {
		| RawStrippedState::Pdu(raw) if serves_create(room_id, event) =>
			serde_json::from_str::<CanonicalJsonObject>(raw.get()).ok(),
		| _ => None,
	});

	let Some(mut create) = create else {
		let stripped = state
			.iter()
			.filter(|event| is_legacy(event))
			.any(|event| serves_create(room_id, event) && is_canonical(event));

		return Ok(match stripped {
			| true => StrippedVerdict::NotPdu,
			| false => StrippedVerdict::Missing,
		});
	};

	create.remove("unsigned");

	// Room-id binding: v12+ rooms hash the create event (MSC4291); earlier
	// versions compare the create event's room_id field.
	let bound = if v12_room_ids(room_version_id) {
		gen_event_id(&create, room_version_id)
			.ok()
			.and_then(|event_id| OwnedRoomId::from_parts('!', event_id.localpart(), None).ok())
			.is_some_and(|expected| expected == room_id)
	} else {
		create
			.get("room_id")
			.and_then(CanonicalJsonValue::as_str)
			.is_some_and(|id| id == room_id.as_str())
	};

	if !bound {
		return Ok(StrippedVerdict::WrongRoom);
	}

	if self
		.services
		.server_keys
		.verify_event(&create, Some(room_version_id))
		.await
		.is_err()
	{
		return Ok(StrippedVerdict::BadSignature);
	}

	Ok(StrippedVerdict::Valid)
}

/// Validate the entries beside the create event in a federated invite's stripped
/// state (MSC4311), up to the first that fails.
///
/// An event of another room is looked for in all of them first, since a room
/// version can refuse it while the policy tolerates the other faults. With
/// `fetch`, missing signing keys are fetched, within `ENTRIES_LIMIT` for all
/// entries, and running out of time is a failure. Without it nobody is contacted,
/// and an event signed with keys not held here passes unverified.
#[implement(Service)]
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		%room_id,
	),
)]
pub async fn validate_stripped_entries(
	&self,
	state: &[RawStrippedState],
	room_id: &RoomId,
	room_version_id: &RoomVersionId,
	fetch: bool,
) -> Result<StrippedVerdict> {
	let rules = room_version_rules(room_version_id)?;

	if state
		.iter()
		.any(|entry| is_elsewhere(entry, room_id))
	{
		return Ok(StrippedVerdict::WrongRoom);
	}

	let failures = state
		.iter()
		.filter(|entry| !occupies_cell(entry, &StateEventType::RoomCreate, ""))
		.stream()
		.then(|entry| self.entry_verdict(entry, room_id, room_version_id, &rules, fetch))
		.ready_filter(|verdict| verdict.ne(&StrippedVerdict::Valid));

	// In turn, so that a server's keys are fetched once for all its entries.
	let verdict = within(ENTRIES_LIMIT, pin!(failures).next(), "keys took too long")
		.await
		.map_or(StrippedVerdict::BadSignature, |failure| {
			failure.unwrap_or(StrippedVerdict::Valid)
		});

	Ok(verdict)
}

/// Whether a full event names another room than the invite does.
///
/// The create event of a room version whose IDs are create events names none, and
/// is checked against the ID by itself.
fn is_elsewhere(entry: &RawStrippedState, room_id: &RoomId) -> bool {
	!is_legacy(entry)
		&& !occupies_cell(entry, &StateEventType::RoomCreate, "")
		&& serde_json::from_str(entry_json(entry))
			.is_ok_and(|placed: Placed<'_>| placed.room_id != room_id.as_str())
}

/// A redacted event passes: its signatures hold although its content hash does
/// not match.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn entry_verdict(
	&self,
	entry: &RawStrippedState,
	room_id: &RoomId,
	room_version_id: &RoomVersionId,
	rules: &RoomVersionRules,
	fetch: bool,
) -> StrippedVerdict {
	let pdu = match entry {
		| RawStrippedState::Pdu(raw) =>
			serde_json::from_str::<CanonicalJsonObject>(raw.get()).ok(),
		| _ => None,
	};

	// Only an event with a type can be put into the room version's format.
	let Some(pdu) = pdu.filter(|_| cell(entry).is_some()) else {
		return StrippedVerdict::NotPdu;
	};

	let server_keys = &self.services.server_keys;
	let verified = fetch
		.then_async(|| server_keys.verify_event(&pdu, Some(room_version_id)))
		.unwrap_or_else_async(|| server_keys.verify_event_no_fetch(&pdu, room_version_id))
		.await;

	if verified.is_err_and(|error| fetch || !is_unknown_key(&error)) {
		return StrippedVerdict::BadSignature;
	}

	gen_event_id(&pdu, room_version_id)
		.and_then(|event_id| Pdu::from_measured_federation(room_id, &event_id, pdu, rules))
		.map_or(StrippedVerdict::NotPdu, |_| StrippedVerdict::Valid)
}

/// Whether an event could not be verified for want of a key.
///
/// That says nothing against the event while nobody is asked for the key. Once
/// keys are fetched, a server that gives none has not vouched for it.
fn is_unknown_key(error: &Error) -> bool {
	use VerificationError::{NoPublicKeysForEntity, NoSupportedSignatureForEntity};

	matches!(
		error,
		Error::Signatures(NoPublicKeysForEntity(_) | NoSupportedSignatureForEntity(_))
	)
}

fn serves_create(room_id: &RoomId, state: &RawStrippedState) -> bool {
	occupies_cell(state, &StateEventType::RoomCreate, "")
		&& into_client_stripped(room_id, state).is_some()
}

fn is_canonical(state: &RawStrippedState) -> bool {
	serde_json::from_str::<CanonicalJsonObject>(entry_json(state)).is_ok()
}

#[cfg(test)]
#[expect(
	deprecated,
	reason = "Matrix 1.16 still permits receiving the legacy stripped variant for backwards \
	          compatibility."
)]
mod tests {
	use ruma::{
		RoomVersionId, api::federation::membership::RawStrippedState, event_id,
		events::StateEventType, room_id, serde::Raw, user_id,
	};
	use serde_json::{Value as JsonValue, json, value::RawValue as RawJsonValue};
	use tuwunel_core::{Result, at};

	use super::{
		StrippedVerdict::{BadSignature, Missing, NotPdu, Valid, WrongRoom},
		dedup_stripped_state, enforce_stripped, entry_json, into_client_stripped, is_legacy,
		occupies_cell, serves_create, state_cell, without_member,
	};
	use crate::test_utils::{
		fixture, loopback, pdu_json, signed_state, with_field, with_state_key,
	};

	#[test]
	fn a_missing_create_rejects_in_v12_rooms_without_enforcement() {
		assert!(enforce_stripped(Missing, true, false));
		assert!(enforce_stripped(WrongRoom, true, false));
		assert!(!enforce_stripped(NotPdu, true, false));
		assert!(!enforce_stripped(Missing, false, false));
		assert!(enforce_stripped(Missing, false, true));
	}

	#[test]
	fn a_cells_first_pdu_wins_over_an_earlier_legacy_entry() {
		let deduped = dedup_stripped_state(vec![
			legacy(&create("@forged:example.org")),
			pdu(&create("@genuine:example.org")),
		]);

		assert_eq!(senders(&deduped), ["@genuine:example.org"]);
	}

	#[test]
	fn a_cell_holding_no_pdu_keeps_its_first_legacy_entry() {
		let deduped = dedup_stripped_state(vec![
			legacy(&create("@first:example.org")),
			legacy(&create("@second:example.org")),
		]);

		assert_eq!(senders(&deduped), ["@first:example.org"]);
	}

	#[test]
	fn distinct_cells_all_survive_in_order() {
		let deduped = dedup_stripped_state(vec![
			pdu(&create("@creator:example.org")),
			pdu(&member("@alice:example.org", "@alice:example.org")),
			pdu(&member("@bob:example.org", "@alice:example.org")),
		]);

		assert_eq!(deduped.len(), 3);
		assert_eq!(state_cell(&deduped[0]).expect("a cell").0, StateEventType::RoomCreate);
	}

	#[test]
	fn an_entry_without_a_readable_cell_drops() {
		let deduped = dedup_stripped_state(vec![
			pdu(&json!({"sender": "@alice:example.org", "content": {}})),
			pdu(&create("@creator:example.org")),
		]);

		assert_eq!(senders(&deduped), ["@creator:example.org"]);
	}

	#[test]
	fn the_invitees_membership_cell_never_survives() {
		let state = vec![
			pdu(&member("@invitee:example.org", "@forged:example.org")),
			pdu(&member("@other:example.org", "@alice:example.org")),
			pdu(&create("@creator:example.org")),
		];

		let kept: Vec<_> = without_member(state, user_id!("@invitee:example.org")).collect();

		assert_eq!(senders(&kept), ["@alice:example.org", "@creator:example.org"]);
	}

	#[test]
	fn an_all_legacy_array_survives_with_every_cell_intact() {
		let name = json!({
			"type": "m.room.name",
			"state_key": "",
			"sender": "@creator:example.org",
			"content": {"name": "a room"},
		});

		let deduped = dedup_stripped_state(vec![
			legacy(&create("@creator:example.org")),
			legacy(&member("@alice:example.org", "@alice:example.org")),
			legacy(&name),
		]);

		assert_eq!(deduped.len(), 3);
		assert!(deduped.iter().all(is_legacy));
		assert_eq!(senders(&deduped), [
			"@creator:example.org",
			"@alice:example.org",
			"@creator:example.org"
		]);
	}

	#[test]
	fn a_cell_spelled_with_escapes_still_reads() {
		// "m.room.member" with an escaped 'm', which a borrowing deserializer
		// cannot read out of the source buffer.
		let escaped = raw_pdu(
			r#"{"type":"m.room.\u006dember","state_key":"@invitee:example.org",
			   "sender":"@forged:example.org","content":{"membership":"invite"}}"#,
		);

		let invitee = user_id!("@invitee:example.org");

		assert!(occupies_cell(&escaped, &StateEventType::RoomMember, invitee.as_str()));

		assert!(
			without_member(vec![escaped], invitee)
				.next()
				.is_none()
		);
	}

	#[test]
	fn a_legacy_entry_reaches_clients_pruned_to_its_four_keys() {
		let entry = legacy(&json!({
			"type": "m.room.name",
			"state_key": "",
			"sender": "@creator:example.org",
			"content": {"name": "a room"},
			"origin_server_ts": 1,
			"room_id": "!room:example.org",
			"event_id": "$name",
			"unsigned": {"age": 1},
		}));

		let pruned = json!({
			"type": "m.room.name",
			"state_key": "",
			"sender": "@creator:example.org",
			"content": {"name": "a room"},
		});

		assert_eq!(client(&entry), Some(pruned));
	}

	fn client(entry: &RawStrippedState) -> Option<JsonValue> {
		into_client_stripped(room_id!("!room:example.org"), entry)
			.map(|raw| serde_json::from_str(raw.json().get()).expect("valid json"))
	}

	#[test]
	fn a_legacy_entry_outside_the_client_schema_drops() {
		let sender = "@creator:example.org";
		let entries = [
			json!({"state_key": "", "sender": sender, "content": {}}),
			json!({"type": "m.room.create", "sender": sender, "content": {}}),
			json!({"type": "m.room.create", "state_key": "", "content": {}}),
			json!({"type": "m.room.create", "state_key": "", "sender": sender}),
			json!({"type": "m.room.create", "state_key": 0, "sender": sender, "content": {}}),
			json!({"type": "m.room.create", "state_key": "", "sender": null, "content": {}}),
			json!({"type": "m.room.create", "state_key": "", "sender": 5, "content": {}}),
			json!({"type": "m.room.create", "state_key": "", "sender": "alice", "content": {}}),
			json!({"type": "m.room.create", "state_key": "", "sender": "@alice", "content": {}}),
			json!({"type": "m.room.create", "state_key": "", "sender": sender, "content": "x"}),
			json!({"type": "m.room.create", "state_key": "", "sender": sender, "content": []}),
		];

		for entry in &entries {
			assert!(client(&legacy(entry)).is_none(), "{entry}");
		}

		let duplicated = raw_legacy(
			r#"{"type":"m.room.create","state_key":"","sender":"@a:example.org",
			   "sender":"@b:example.org","content":{}}"#,
		);

		assert!(client(&duplicated).is_none(), "a duplicated key drops");
	}

	#[test]
	fn a_legacy_entry_spelled_with_escapes_still_prunes() {
		// "m.room.name" and the sender each with an escaped character, which a
		// borrowing string deserializer cannot read out of the source buffer.
		let entry = raw_legacy(
			r#"{"type":"m.room.\u006eame","state_key":"","sender":"@\u0063reator:example.org",
			   "content":{"name":"a\nroom"},"origin_server_ts":1}"#,
		);

		let pruned = json!({
			"type": "m.room.name",
			"state_key": "",
			"sender": "@creator:example.org",
			"content": {"name": "a\nroom"},
		});

		assert_eq!(client(&entry), Some(pruned));
	}

	#[test]
	fn only_a_create_a_client_can_be_served_counts() {
		let room_id = room_id!("!room:example.org");
		let served = legacy(&create("@creator:example.org"));
		let incomplete = pdu(&create("@creator:example.org"));
		let other = legacy(&member("@alice:example.org", "@alice:example.org"));
		let unqualified = legacy(&create("alice"));
		let senderless =
			legacy(&json!({"type": "m.room.create", "state_key": "", "content": {}}));

		assert!(serves_create(room_id, &served));
		assert!(!serves_create(room_id, &senderless), "a legacy create without a sender");
		assert!(!serves_create(room_id, &unqualified), "a sender that is not a user ID");
		assert!(!serves_create(room_id, &incomplete), "a PDU missing its event fields");
		assert!(!serves_create(room_id, &other), "not a create");
	}

	#[test]
	fn a_full_event_naming_others_in_pairs_drops() {
		let room_id = room_id!("!room:example.org");
		let sender = user_id!("@creator:example.org");
		let event_id = event_id!("$create:example.org");
		let kind = StateEventType::RoomCreate;
		let create = with_state_key(pdu_json(event_id, room_id, sender, &kind, &json!({})), "");

		for field in ["prev_events", "auth_events"] {
			let naming = |reference| pdu(&with_field(create.clone(), field, json!([reference])));
			let bare = naming(json!(event_id));
			let paired = naming(json!([event_id, { "sha256": "hash" }]));

			assert!(serves_create(room_id, &bare), "{field}");
			assert!(client(&paired).is_none(), "{field}");
			assert!(!serves_create(room_id, &paired), "{field}");
		}
	}

	#[test]
	fn a_full_create_requires_object_content() {
		let room_id = room_id!("!room:example.org");
		let sender = user_id!("@creator:example.org");
		let event_id = event_id!("$create:example.org");
		let create = |content: &JsonValue| {
			let event = pdu_json(event_id, room_id, sender, &StateEventType::RoomCreate, content);

			pdu(&with_state_key(event, ""))
		};

		let content = json!({"room_version": "12", "x": 1});
		let valid = create(&content);

		assert!(serves_create(room_id, &valid));
		assert_eq!(client(&valid).expect("full create")["content"], content);

		for content in [
			json!([]),
			json!("string"),
			json!(1),
			json!(true),
			json!(null),
			json!({"room_version": "12", "x": 1.5}),
		] {
			let entry = create(&content);

			assert!(client(&entry).is_none(), "{content}");
			assert!(!serves_create(room_id, &entry), "{content}");
		}
	}

	/// Each entry beside the create event is a full PDU of the room, signed by its
	/// sender's server.
	///
	/// A redacted entry passes, its signatures being those of the redacted form.
	/// So does one signed with a key not held here, unless keys are fetched. The
	/// create event is judged elsewhere, and the first failure is the verdict.
	#[tokio::test]
	async fn entries_are_checked_beside_the_create() -> Result {
		let Some(fixture) = fixture(loopback()).await? else {
			return Ok(());
		};

		let services = &fixture.services;
		let room_id = room_id!("!room:localhost");
		let signed = |room_id, topic: &str| {
			let content = json!({"topic": topic});

			signed_state(services, room_id, "m.room.topic", "", &content).map(at!(1))
		};

		let good = signed(room_id, "good")?;
		let other = signed(room_id, "other")?;
		let elsewhere = signed(room_id!("!other:localhost"), "good")?;
		let redacted = with_field(good.clone(), "content", json!({}));
		let forged = with_field(good.clone(), "signatures", other["signatures"].clone());
		let no_type = with_field(good.clone(), "type", json!(null));
		let unknown = with_field(
			with_field(good.clone(), "sender", json!("@carol:127.0.0.1:2")),
			"signatures",
			json!({"127.0.0.1:2": {"ed25519:unknown": "c2lnbmF0dXJl"}}),
		);

		let verdict = async |entries: &[RawStrippedState], fetch: bool| {
			services
				.membership
				.validate_stripped_entries(entries, room_id, &RoomVersionId::V11, fetch)
				.await
		};

		for fetch in [false, true] {
			for passes in [&good, &redacted] {
				let entries = [legacy(&create("@bob:localhost")), pdu(passes)];

				assert_eq!(verdict(&entries, fetch).await?, Valid, "{passes}");
			}

			assert_eq!(verdict(&[pdu(&good), pdu(&elsewhere)], fetch).await?, WrongRoom);
			assert_eq!(verdict(&[pdu(&good), pdu(&forged)], fetch).await?, BadSignature);
			assert_eq!(verdict(&[legacy(&good), pdu(&forged)], fetch).await?, NotPdu);
			assert_eq!(verdict(&[legacy(&good), pdu(&elsewhere)], fetch).await?, WrongRoom);
			assert_eq!(verdict(&[pdu(&no_type)], fetch).await?, NotPdu);
		}

		assert_eq!(verdict(&[pdu(&unknown)], false).await?, Valid);
		assert_eq!(verdict(&[pdu(&unknown)], true).await?, BadSignature);

		Ok(())
	}

	fn legacy(event: &JsonValue) -> RawStrippedState {
		RawStrippedState::Stripped(
			Raw::new(event)
				.expect("valid json")
				.cast_unchecked(),
		)
	}

	fn raw_legacy(json: &str) -> RawStrippedState {
		RawStrippedState::Stripped(Raw::from_json_string(json.to_owned()).expect("valid json"))
	}

	fn raw_pdu(json: &str) -> RawStrippedState {
		RawStrippedState::Pdu(RawJsonValue::from_string(json.to_owned()).expect("valid json"))
	}

	fn pdu(event: &JsonValue) -> RawStrippedState {
		RawStrippedState::Pdu(
			Raw::<JsonValue>::new(event)
				.expect("valid json")
				.into_json(),
		)
	}

	fn create(sender: &str) -> JsonValue {
		json!({"type": "m.room.create", "state_key": "", "sender": sender, "content": {}})
	}

	fn member(user_id: &str, sender: &str) -> JsonValue {
		json!({
			"type": "m.room.member",
			"state_key": user_id,
			"sender": sender,
			"content": {"membership": "invite"},
		})
	}

	fn senders(state: &[RawStrippedState]) -> Vec<String> {
		state
			.iter()
			.map(|entry| {
				let value: JsonValue =
					serde_json::from_str(entry_json(entry)).expect("valid json");

				value["sender"]
					.as_str()
					.expect("a sender")
					.to_owned()
			})
			.collect()
	}
}
