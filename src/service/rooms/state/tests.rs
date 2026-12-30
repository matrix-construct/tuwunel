//! Tests the state service against seeded rows.
//!
//! For the invite and knock room summaries, a state entry whose event is missing from storage, one whose short event ID
//! no longer maps back, and one naming a stored stripped event each warn and
//! are omitted, from the federation summary and the stripped one alike. A key
//! absent from the state is skipped quietly. A room with no snapshot warns once
//! for the federation summary and stays quiet for the stripped one, which a
//! reset can reach before the room's first snapshot. A forward extremity row
//! that does not decode reads back as an error beside the rows that do, and an
//! event's state over a room pointer that does not decode is refused. An auth
//! event read omits a key never interned, a cell absent from the state, an
//! event that no longer maps back and one not stored, and fails over a snapshot
//! that does not load. A summary and an auth event read each resolve the room's
//! state handle once, whichever store holds the state.
//!
//! A room's version is stored by the first read that finds it, and answers later
//! ones until the room's state is forced or the caches are cleared. A forced
//! state or a purge during the load keeps the old version from staying stored.

use std::{iter::once, sync::Arc};

use futures::{StreamExt, TryFutureExt};
use ruma::{
	CanonicalJsonObject, EventId, OwnedEventId, RoomId, RoomVersionId, UserId, event_id,
	events::{StateEventType, TimelineEventType},
	room_id,
	room_version_rules::AuthorizationRules,
	user_id,
};
use serde_json::{Value, from_str, json, value::RawValue as RawJsonValue};
use tuwunel_core::{
	Result,
	config::Figment,
	utils::{calculate_hash, result::NotFound},
};
use tuwunel_database::{KeyBuf, SEP};
use tuwunel_matrix::{EventTypeExt, PduEvent, TypeStateKey, room::state::resolution::StateMap};

use crate::{
	Service, Services,
	rooms::state_compressor::{CompressedState, CompressedStateEvent},
	test_utils::{
		Warnings, WatchedRow, compress_state, fixture, json_events, mixed_fixture, one_write,
		pdu_json, save_room_state, set_room_state, store_outlier, with_state_key,
	},
};

type Summary = (Vec<Value>, Warnings);

#[tokio::test]
async fn summary_logs_unreadable_entries_and_skips_absent_ones() -> Result {
	omits_unreadable_entries(summarize).await
}

#[tokio::test]
async fn stripped_summary_logs_unreadable_entries_and_skips_absent_ones() -> Result {
	omits_unreadable_entries(summarize_stripped).await
}

#[tokio::test]
async fn summary_warns_once_for_a_room_without_a_snapshot() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let (summary, warnings) = summarize(&fixture.services).await?;

	assert_eq!(summary.len(), 1, "only the invite is served");
	assert_eq!(warnings.count(), 1, "one warning covers the whole snapshot");
	assert!(warnings.warned("room_id", room().as_str()));

	Ok(())
}

#[tokio::test]
async fn stripped_summary_stays_quiet_for_a_room_without_a_snapshot() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let (summary, warnings) = summarize_stripped(&fixture.services).await?;

	assert_eq!(summary.len(), 1, "only the invite is served");
	assert_eq!(warnings.count(), 0, "a room yet to gain a snapshot is no fault");

	Ok(())
}

#[tokio::test]
async fn an_undecodable_forward_extremity_row_reads_back_as_an_error() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let state = &fixture.services.state;
	let room = room_id!("!extremities:localhost");
	let readable = event_id!("$readable");
	let state_lock = state.mutex.lock(room).await;

	state
		.set_forward_extremities(room, once(readable), &state_lock)
		.await?;

	let undecodable = [room.as_bytes(), &[SEP], b"\xC3\x28"].concat();

	fixture.services.db["roomid_pduleaves"].insert(&undecodable, b"");

	let rows: Vec<_> = state
		.forward_extremities_checked(room)
		.map(|row| row.map(ToOwned::to_owned).ok())
		.collect()
		.await;

	assert_eq!(rows, [Some(readable.to_owned()), None], "only the undecodable row errs");

	Ok(())
}

/// An event's state over a room pointer that does not decode is refused, writing
/// neither the snapshot nor the event's association.
///
/// Read as absent, the pointer would leave the snapshot a root delta.
#[tokio::test]
async fn event_state_over_an_unreadable_pointer_is_refused() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!pointer:localhost");
	let event_id = event_id!("$pointer:localhost");
	let entry = compress_state(services, &StateEventType::RoomCreate, "", event_id).await;
	let state: Arc<CompressedState> = Arc::new([entry].into());
	let digest = calculate_hash(state.iter().map(CompressedStateEvent::as_slice));

	services.db["roomid_shortstatehash"].insert(room.as_bytes(), b"bad");

	let set = services
		.state
		.set_event_state(event_id, room, state)
		.await;

	let association = services.state.pdu_shortstatehash(event_id).await;
	let mapping = services.short.get_shortstatehash(&digest).await;
	let unreadable = services
		.state
		.get_room_shortstatehash(room)
		.await
		.expect_err("the pointer must be unreadable");

	let refused = set.expect_err("the event's state must be refused");

	assert_eq!(refused.to_string(), unreadable.to_string(), "the pointer's read error");
	assert!(association.is_missing(), "with no association");
	assert!(mapping.is_missing(), "and no snapshot");

	Ok(())
}

#[tokio::test]
async fn a_stored_version_answers_without_the_rooms_state() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	save_created_room(services).await?;

	let loaded = services.state.get_room_version(room()).await?;

	services.db["roomid_shortstatehash"].remove(room());

	let stored = services.state.get_room_version(room()).await?;

	services.state.clear_cache().await;

	let cleared = services.state.get_room_version(room()).await;

	assert_eq!(loaded, RoomVersionId::V11);
	assert_eq!(stored, RoomVersionId::V11, "the stored version needs no state");
	assert!(cleared.is_not_found(), "clearing the caches drops it");

	Ok(())
}

async fn save_created_room(services: &Services) -> Result {
	let state = created(services, event_id!("$create:localhost"), "11").await?;

	save_room_state(services, room(), state).await?;

	Ok(())
}

async fn created(
	services: &Services,
	event_id: &EventId,
	version: &str,
) -> Result<Arc<CompressedState>> {
	let content = json!({ "room_version": version });
	let create = store(services, &StateEventType::RoomCreate, event_id, &content).await?;

	Ok(Arc::new([create].into()))
}

#[tokio::test]
async fn an_unknown_room_stores_no_version() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let unknown = services.state.get_room_version(room()).await;
	let row = services.db["roomid_version"].get(room()).await;

	save_created_room(services).await?;

	let version = services.state.get_room_version(room()).await?;

	assert!(unknown.is_not_found(), "a room without state has no version");
	assert!(row.is_missing(), "and none is stored for it");
	assert_eq!(version, RoomVersionId::V11, "its state then gives one");

	Ok(())
}

#[tokio::test]
async fn an_unreadable_version_row_is_read_again_and_replaced() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	save_created_room(services).await?;
	services.db["roomid_version"].insert(room(), b"\xC3\x28");

	let version = services.state.get_room_version(room()).await?;
	let row = services.db["roomid_version"].get(room()).await?;

	assert_eq!(version, RoomVersionId::V11, "the create event gives the version");
	assert_eq!(&*row, b"11", "which replaces the row");

	Ok(())
}

/// A room whose state is forced takes the version of the forced create event.
///
/// A dishonest server can send another create event than the one held, and the
/// old version would give the room's later events the wrong IDs and signatures.
#[tokio::test]
async fn forcing_a_rooms_state_drops_its_stored_version() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let before = created(services, event_id!("$create:localhost"), "10").await?;
	let other = event_id!("$other-create:localhost");
	let create_key = StateEventType::RoomCreate.with_state_key("");
	let forced: StateMap<_> = [(create_key, other.to_owned())].into();

	created(services, other, "11").await?;
	save_room_state(services, room(), before).await?;

	let replaced = services.state.get_room_version(room()).await?;
	let lock = services.state.mutex.lock(room()).await;

	services
		.state
		.force_state(room(), &forced, &lock)
		.await?;

	let version = services.state.get_room_version(room()).await?;

	assert_eq!(replaced, RoomVersionId::V10);
	assert_eq!(version, RoomVersionId::V11, "the forced create event's version");

	Ok(())
}

/// A forced state that commits while the version loads leaves the forced create
/// event's version, not the loaded one.
///
/// The pointer moves as the version is stored, the last moment at which the
/// forced state's own removal of the row can have come too early.
#[tokio::test]
async fn a_version_loaded_before_a_forced_state_is_not_kept() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let before = created(services, event_id!("$create:localhost"), "10").await?;
	let after = created(services, event_id!("$other-create:localhost"), "11").await?;
	let forced = services
		.state_compressor
		.save_state(room(), after)
		.await?
		.shortstatehash;

	save_room_state(services, room(), before).await?;

	load_overtaken(services, move |services| {
		services.db["roomid_shortstatehash"].insert(room(), forced.to_be_bytes());
	})
	.await?;

	let version = services.state.get_room_version(room()).await?;

	assert_eq!(version, RoomVersionId::V11, "the forced create event's version");

	Ok(())
}

/// A purge that commits while the version loads leaves no stored version.
///
/// The pointer goes as the version is stored, so the load finds none to compare
/// with the snapshot it read.
#[tokio::test]
async fn a_version_loaded_before_a_purge_is_not_kept() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	save_created_room(services).await?;

	load_overtaken(services, |services| {
		services.db["roomid_shortstatehash"].remove(room());
	})
	.await?;

	let row = services.db["roomid_version"].get(room()).await;

	assert!(row.is_missing(), "a purged room keeps no version");

	Ok(())
}

/// A purge removes the stored version no earlier than the state pointer.
///
/// Removed earlier, a version loading meanwhile could be stored in between and
/// find the pointer where it was.
#[tokio::test]
async fn a_purge_removes_the_version_with_the_pointer() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	save_created_room(services).await?;
	services.state.get_room_version(room()).await?;

	let lock = services.state.mutex.lock(room()).await;
	let purge = async {
		services
			.state
			.delete_room_shortstatehash(room(), &lock)
	};

	let removed = one_write(services, &version_row(), purge, |services| {
		services.db["roomid_shortstatehash"]
			.get_blocking(room())
			.is_err()
	})
	.await?;

	assert_eq!(removed, [Some(true)], "the pointer outlives the version");

	Ok(())
}

/// Loads the room's version, moving its state pointer by `replace` as the
/// version is stored.
///
/// A replacement that commits earlier in the load finds no version to delete, so
/// it leaves the same rows.
async fn load_overtaken<Replace>(services: &Arc<Services>, replace: Replace) -> Result
where
	Replace: Fn(&Services) + Clone + Send + Sync + 'static,
{
	let load = services
		.state
		.get_room_version(room())
		.map_ok(|_| ());

	let stored = one_write(services, &version_row(), load, move |services| {
		replace(services);
		true
	})
	.await?;

	assert_eq!(stored, [Some(true)], "the load stores no version");

	Ok(())
}

fn version_row() -> [WatchedRow; 1] {
	[("roomid_version", KeyBuf::from_slice(room().as_bytes()))]
}

/// An auth event read serves each required cell and omits the ones it cannot.
///
/// The power levels have no stored PDU, the join rules' short event ID no longer
/// maps back, the sender's member key is interned with no cell, and the
/// target's was never interned, so only the create event is served.
#[tokio::test]
async fn auth_events_read_each_cell_and_omit_what_is_missing() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let create_id = event_id!("$create:localhost");
	let create_content = json!({"room_version": "11"});
	let power_levels_id = event_id!("$power-levels:localhost");
	let create = store(services, &StateEventType::RoomCreate, create_id, &create_content).await?;
	let power_levels =
		compress_state(services, &StateEventType::RoomPowerLevels, "", power_levels_id).await;

	let join_rules =
		compress_state(services, &StateEventType::RoomJoinRules, "", unmapped()).await;

	// Interned but absent from the state, so its point read misses the snapshot.
	services
		.short
		.get_or_create_shortstatekey(&StateEventType::RoomMember, sender().as_str())
		.await?;

	let state = [create, power_levels, join_rules];
	let shortstatehash = services
		.state
		.set_event_state(create_id, room(), Arc::new(state.into()))
		.await?;

	set_room_state(services, room(), shortstatehash).await;
	unmap(services, unmapped()).await?;

	let served = auth_keys(services)
		.map_err(|error| error.to_string())
		.await;

	let create: TypeStateKey = (StateEventType::RoomCreate, "".into());

	assert_eq!(served, Ok(vec![create]), "only the create event is served");

	Ok(())
}

/// Deletes an event's reverse short ID row, so its short event ID no longer
/// maps back.
///
/// The forward row stays, so a snapshot still names the event by its short ID.
async fn unmap(services: &Services, event_id: &EventId) -> Result {
	let shorteventid = services
		.short
		.get_or_create_shorteventid(event_id)
		.await?;

	services.db["shorteventid_eventid"].del(shorteventid);

	Ok(())
}

#[tokio::test]
async fn summary_resolves_its_snapshot_once() -> Result {
	let Some((fixture, mixed)) = mixed_fixture().await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (membership, membership_json) = invite()?;
	let summarized = |snapshot| {
		services.state.summary_pdus_at(
			&membership,
			&membership_json,
			&RoomVersionId::V11,
			Ok(snapshot),
		)
	};

	let expected = summarized(mixed.legacy[1]).await;
	let (resolved, summary) = services
		.state_accessor
		.resolutions(summarized(mixed.manifold[1]))
		.await;

	let texts = |summary: Vec<Box<RawJsonValue>>| -> Vec<_> {
		summary
			.iter()
			.map(|served| served.get().to_owned())
			.collect()
	};

	let expected = texts(expected);

	assert_eq!(
		expected.len(),
		4,
		"the create, the name, the topic and the invite: {expected:?}"
	);

	assert_eq!(texts(summary), expected, "the summary of the same state, on the manifold");
	assert_eq!(resolved, 1, "every cell reads by one resolution of the snapshot");

	Ok(())
}

#[tokio::test]
async fn auth_events_resolve_the_pointer_once() -> Result {
	let Some((fixture, mixed)) = mixed_fixture().await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let content: &RawJsonValue = from_str(r#"{"membership": "join"}"#)?;
	let include_create = true;
	let read = || {
		services
			.state
			.get_auth_events(
				&mixed.room_id,
				&TimelineEventType::RoomMember,
				user_id!("@alice:localhost"),
				Some("@bob:localhost"),
				content,
				&AuthorizationRules::V11,
				include_create,
			)
			.map_ok(event_ids)
	};

	set_room_state(services, &mixed.room_id, mixed.legacy[1]).await;

	let expected = read().await?;

	set_room_state(services, &mixed.room_id, mixed.manifold[1]).await;

	let (resolved, events) = services.state_accessor.resolutions(read()).await;

	assert_eq!(expected.len(), 3, "the create and both member events: {expected:?}");
	assert_eq!(events?, expected, "the auth events of the same state, on the manifold");
	assert_eq!(resolved, 1, "every auth type reads by one resolution of the pointer");

	Ok(())
}

fn event_ids(events: StateMap<PduEvent>) -> StateMap<OwnedEventId> {
	events
		.into_iter()
		.map(|(key, pdu)| (key, pdu.event_id))
		.collect()
}

/// An auth event read over a room pointer whose snapshot does not load fails.
///
/// The create key is interned, so the point read gets past the key lookup to
/// the snapshot's load, whose failure must not read as an absent cell.
#[tokio::test]
async fn auth_events_over_an_unloadable_snapshot_fail() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	services
		.short
		.get_or_create_shortstatekey(&StateEventType::RoomCreate, "")
		.await?;

	set_room_state(services, room(), 1 << 40).await;

	let error = auth_keys(services)
		.await
		.expect_err("the snapshot's load error must propagate");

	assert!(!error.is_not_found(), "a load error is not an absent cell: {error}");

	Ok(())
}

async fn omits_unreadable_entries<Summarize>(summarize: Summarize) -> Result
where
	Summarize: AsyncFn(&Services) -> Result<Summary>,
{
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	seed(services).await?;

	let (summary, warnings) = summarize(services).await?;
	let types: Vec<_> = summary
		.iter()
		.map(|served| &served["type"])
		.collect();

	assert_eq!(
		types,
		["m.room.create", "m.room.encryption", "m.room.member"],
		"only the stored PDUs and the invite are served, in order"
	);

	assert_eq!(warnings.count(), 3, "only the three unreadable entries warn");
	assert!(warnings.warned("event_id", missing().as_str()));
	assert!(warnings.warned("event_id", stripped().as_str()));
	assert!(warnings.warned("event_type", "m.room.join_rules"));

	Ok(())
}

async fn seed(services: &Services) -> Result {
	let room_id = room();
	let create_id = event_id!("$create:localhost");
	let create_content = json!({"room_version": "11"});
	let encryption_id = event_id!("$encryption:localhost");
	let encryption_content = json!({"algorithm": "m.megolm.v1.aes-sha2"});
	let avatar_type = StateEventType::RoomAvatar;
	let stripped_state = json!({
		"event_id": stripped(), "room_id": room_id, "type": avatar_type, "state_key": "",
		"sender": sender(), "content": {},
	});

	// Interned but absent from the state, so its lookup misses the snapshot.
	services
		.short
		.get_or_create_shortstatekey(&StateEventType::RoomName, "")
		.await?;

	let create = store(services, &StateEventType::RoomCreate, create_id, &create_content).await?;
	let join_rules =
		compress_state(services, &StateEventType::RoomJoinRules, "", unmapped()).await;

	// Stored the way a knock stored the stripped state in an earlier release.
	let avatar = store_outlier(services, &avatar_type, "", stripped(), stripped_state).await?;
	let encryption =
		store(services, &StateEventType::RoomEncryption, encryption_id, &encryption_content)
			.await?;

	let topic = compress_state(services, &StateEventType::RoomTopic, "", missing()).await;
	let state = [create, join_rules, avatar, encryption, topic];
	let shortstatehash = services
		.state
		.set_event_state(create_id, room_id, Arc::new(state.into()))
		.await?;

	set_room_state(services, room_id, shortstatehash).await;
	unmap(services, unmapped()).await
}

async fn store(
	services: &Services,
	event_type: &StateEventType,
	event_id: &EventId,
	content: &Value,
) -> Result<CompressedStateEvent> {
	let pdu = event(event_type, event_id, "", content);

	store_outlier(services, event_type, "", event_id, pdu).await
}

fn event(
	event_type: &StateEventType,
	event_id: &EventId,
	state_key: &str,
	content: &Value,
) -> Value {
	with_state_key(pdu_json(event_id, room(), sender(), event_type, content), state_key)
}

async fn summarize(services: &Services) -> Result<Summary> {
	let (membership, membership_json) = invite()?;
	let warnings = Warnings::capture();
	let summary = services
		.state
		.summary_pdus(&membership, &membership_json, &RoomVersionId::V11)
		.await
		.iter()
		.map(|served| from_str(served.get()))
		.collect::<Result<_, _>>()?;

	Ok((summary, warnings))
}

async fn summarize_stripped(services: &Services) -> Result<Summary> {
	let (membership, _) = invite()?;
	let warnings = Warnings::capture();
	let summary = services.state.summary_stripped(&membership).await;

	Ok((json_events(&summary)?, warnings))
}

/// Reads the auth events of `sender`'s join of a target with no member key.
///
/// A target other than the sender makes the read ask for both member keys, and
/// the join for the join rules, beside the create event and power levels.
async fn auth_keys(services: &Services) -> Result<Vec<TypeStateKey>> {
	let content: &RawJsonValue = from_str(r#"{"membership": "join"}"#)?;

	services
		.state
		.get_auth_events(
			room(),
			&TimelineEventType::RoomMember,
			sender(),
			Some("@target:localhost"),
			content,
			&AuthorizationRules::V11,
			true,
		)
		.map_ok(|events| events.into_keys().collect())
		.await
}

fn invite() -> Result<(PduEvent, CanonicalJsonObject)> {
	let content = json!({"membership": "invite"});
	let invite = event(
		&StateEventType::RoomMember,
		event_id!("$invite:localhost"),
		"@invitee:remote.invalid",
		&content,
	);

	Ok((serde_json::from_value(invite.clone())?, serde_json::from_value(invite)?))
}

fn room() -> &'static RoomId { room_id!("!summary:localhost") }

fn sender() -> &'static UserId { user_id!("@sender:localhost") }

fn missing() -> &'static EventId { event_id!("$missing-topic:localhost") }

fn stripped() -> &'static EventId { event_id!("$stripped-avatar:localhost") }

fn unmapped() -> &'static EventId { event_id!("$unmapped-join-rules:localhost") }
