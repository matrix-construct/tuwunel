//! A local event's state commits in the event's own write.
//!
//! Each state row's probe reads the event's mapping when the row first
//! notifies, so a row written ahead of the event fails it. A probe on the
//! event's mapping reads the rows when the event's write first notifies, so a
//! row written after the event is missing there and fails that probe.

mod crash;

use std::{iter::once, sync::Arc};

use futures::{FutureExt, TryFutureExt};
use ruma::{
	CanonicalJsonObject, RoomId, RoomVersionId, UserId, event_id,
	events::{
		StateEventType,
		room::{
			create::RoomCreateEventContent,
			member::{MembershipState, RoomMemberEventContent},
			message::RoomMessageEventContent,
			topic::RoomTopicEventContent,
		},
	},
	room_id, user_id,
};
use serde_json::{from_value, to_value};
use tuwunel_core::{Result, config::Figment, itertools::Itertools, utils::result::NotFound};
use tuwunel_database::keyval::KeyBuf;
use tuwunel_matrix::{
	EventTypeExt,
	pdu::{PduBuilder, PduEvent},
};

use super::{
	RoomMutexGuard,
	at_write::{Mapped, Probe, assert_mapped, mapping_probes},
};
use crate::{
	Services,
	rooms::{
		obligations::{
			Audience,
			key::{audience, encode, tag},
		},
		short::ShortStateHash,
		state::event_row::State as EventState,
	},
	test_utils::{
		event_state, fixture, handle_map, invite_only, leaves, one_write, pdu_json,
		state_pointer, state_row_counts, with_state_key,
	},
};

/// An event's state rows as its mapping first notified.
///
/// They are read inside the event's write, so a row a later write adds is not
/// among them.
#[derive(Clone, Copy, Debug)]
struct Seen {
	/// The room's state pointer.
	pointer: Option<ShortStateHash>,

	/// The event's row: the state before it and, once recorded, the one after.
	row: Option<EventState>,

	/// Whether a delta is stored under the pointer's snapshot.
	delta: bool,

	/// Whether the pointer's snapshot's count is still unretired.
	unretired: bool,
}

/// What the probes observed before and during an event's write.
///
/// `before` is the room's pointer read ahead of the append; `seen` holds the
/// rows as the event's mapping first notified.
struct Written {
	before: Option<ShortStateHash>,
	seen: Seen,
	pointer_probe: Probe<Mapped>,
	delta_probe: Probe<Mapped>,
}

/// A state event that changes the room's state commits its state in its write.
///
/// Its row, its snapshot's delta and the room's pointer land with the event, the
/// new snapshot's count still unretired there. The row names the states before
/// and after the event.
#[tokio::test]
async fn a_changed_state_event_commits_its_state_in_its_write() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, creator) = (room_id!("!changed:localhost"), user_id!("@creator:localhost"));
	let state_lock = services.state.mutex.lock(room).await;

	invite_only(services, room, creator, &state_lock).await?;

	let topic = PduBuilder::state("", &RoomTopicEventContent::new("changed".into()));
	let (before, seen) =
		changed_in_one_write(services, room, topic, creator, &state_lock).await?;

	let row = before.map(|before| EventState { before, after: seen.pointer });

	assert!(before.is_some(), "the room held a snapshot");
	assert_ne!(seen.pointer, before, "the room's new snapshot installed");
	assert_eq!(seen.row, row, "the event with the states before and after it");
	assert!(seen.delta, "with its delta");
	assert!(seen.unretired, "its count unretired through the write");

	Ok(())
}

/// A room's create event commits its snapshot and the room's pointer in its
/// write.
///
/// The snapshot is a whole state with no parent, and the create has no row,
/// there being no state before it.
#[tokio::test]
async fn a_create_commits_its_state_in_its_write() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, creator) = (room_id!("!created:localhost"), user_id!("@creator:localhost"));
	let state_lock = services.state.mutex.lock(room).await;
	let _short_id = services
		.short
		.get_or_create_shortroomid(room)
		.await?;

	let content = RoomCreateEventContent {
		room_version: RoomVersionId::V11,
		..RoomCreateEventContent::new_v11()
	};

	let create = PduBuilder::state("", &content);
	let (before, seen) =
		changed_in_one_write(services, room, create, creator, &state_lock).await?;

	let Some(pointer) = seen.pointer else {
		panic!("the room's snapshot installed with the create");
	};

	let state = services
		.state_accessor
		.state_full_keyed_complete(pointer)
		.await?;

	let create_id = leaves(services, room).await.remove(0);
	let row = services
		.state
		.pdu_shortstatehash(&create_id)
		.await;
	let created = (StateEventType::RoomCreate.with_state_key(""), create_id);

	assert_eq!(before, None, "the room held no snapshot");
	assert_eq!(seen.row, None, "no state before the create");
	assert!(row.is_missing(), "and no row, rather than one that does not decode");
	assert!(seen.delta && seen.unretired, "its delta with its count unretired");
	assert_eq!(state, [created], "a whole state, of the create alone");

	Ok(())
}

/// A message keeps the room's snapshot.
///
/// Its write commits its row, naming that snapshot as the state before it and no
/// state after it, and neither a delta nor the room's pointer.
#[tokio::test]
async fn a_message_keeps_the_rooms_state() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, creator) = (room_id!("!message:localhost"), user_id!("@creator:localhost"));
	let state_lock = services.state.mutex.lock(room).await;

	invite_only(services, room, creator, &state_lock).await?;

	let message = PduBuilder::timeline(&RoomMessageEventContent::text_plain("kept"));
	let Written { before, seen, pointer_probe, delta_probe } =
		in_one_write(services, room, message, creator, &state_lock).await?;

	let row = before.map(|before| EventState { before, after: None });

	assert!(before.is_some(), "the room held a snapshot");
	assert_eq!(pointer_probe.readable.get(), None, "the pointer not written");
	assert_eq!(delta_probe.readable.get(), None, "no delta written");
	assert_eq!(seen.row, row, "the event with the room's snapshot before it alone");
	assert_eq!(seen.pointer, before, "which stays the room's");
	assert!(!seen.unretired, "a snapshot whose count retired long before");

	Ok(())
}

/// A state event already its key's entry keeps the room's snapshot.
///
/// It stages its row alone, naming that snapshot both before and after it, and
/// takes no count.
#[tokio::test]
async fn an_unchanged_state_event_keeps_the_rooms_state() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, creator) = (room_id!("!unchanged:localhost"), user_id!("@creator:localhost"));
	let state_lock = services.state.mutex.lock(room).await;

	invite_only(services, room, creator, &state_lock).await?;

	let topic = PduBuilder::state("", &RoomTopicEventContent::new("unchanged".into()));
	let event_id = services
		.timeline
		.build_and_append_pdu(topic, creator, room, &state_lock)
		.await?;

	let pdu = services.timeline.get_pdu(&event_id).await?;
	let pointer = services
		.state
		.get_room_shortstatehash(room)
		.await?;

	let state = services.state.prepare_local_state(&pdu).await?;

	assert!(!state.changes_state(), "the event keeps the snapshot");
	assert_eq!(state.before(), Some(pointer), "the room's");

	let (txn, staged) = services
		.state
		.stage_local_state(services.db.txn(), room, state, &state_lock)
		.await?;

	txn.execute();

	let shorteventid = services.short.get_shorteventid(&event_id).await?;
	let row = EventState { before: pointer, after: Some(pointer) };

	assert_eq!(staged.shortstatehash, pointer, "installing the room's snapshot");
	assert!(staged.count.is_none(), "with no count taken");
	assert_eq!(event_state(services, shorteventid), Some(row), "both its states the snapshot");

	Ok(())
}

/// A local build's federation record names the room's state its event leaves.
///
/// A state event's is the version its own write installs, and a message's the
/// state the room keeps.
#[tokio::test]
#[tracing::instrument(level = "debug")]
async fn a_local_builds_record_names_the_rooms_state_after_it() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, creator) = (room_id!("!recorded:localhost"), user_id!("@creator:localhost"));
	let state_lock = services.state.mutex.lock(room).await;

	invite_only(services, room, creator, &state_lock).await?;

	let before = state_pointer(services, room);
	let topic = PduBuilder::state("", &RoomTopicEventContent::new("recorded".into()));
	let topic = recorded_build(services, room, topic, creator, &state_lock).await?;
	let after = state_pointer(services, room);
	let message = PduBuilder::timeline(&RoomMessageEventContent::text_plain("recorded"));
	let message = recorded_build(services, room, message, creator, &state_lock).await?;

	assert_ne!(after, before, "the topic moved the room's state");
	assert_eq!(topic, (Audience::RoomAndTarget, after), "its record names the state it leaves");
	assert_eq!(message, (Audience::RoomAndTarget, after), "a message's, the state it keeps");

	Ok(())
}

#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		%room,
	),
)]
async fn recorded_build(
	services: &Services,
	room: &RoomId,
	builder: PduBuilder,
	sender: &UserId,
	state_lock: &RoomMutexGuard,
) -> Result<(Audience, Option<ShortStateHash>)> {
	let event_id = services
		.timeline
		.build_and_append_pdu(builder, sender, room, state_lock)
		.await?;

	let id = services.timeline.get_pdu_id(&event_id).await?;
	let value = services.db["roomeffectpdu_obligation"]
		.get(&encode(&id, tag::FEDERATION))
		.await?;

	Ok(audience(&value))
}

/// A profile change keeps the position of the join it replaces.
///
/// The remote join path can append a join without `unsigned`. While the
/// association is still staged, the append reads the replaced join's content,
/// sender and ID from the prepared state.
#[tokio::test]
async fn a_profile_change_reads_the_join_it_replaces() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, creator) = (room_id!("!profile:localhost"), user_id!("@creator:localhost"));
	let state_lock = services.state.mutex.lock(room).await;

	invite_only(services, room, creator, &state_lock).await?;

	let member = creator.as_str();
	let join_id = services
		.state_accessor
		.room_state_get_id(room, &StateEventType::RoomMember, member)
		.await?;

	let joined = services
		.state_cache
		.get_joined_count(room, creator)
		.await?;

	let content = to_value(RoomMemberEventContent {
		displayname: Some("Renamed".to_owned()),
		..RoomMemberEventContent::new(MembershipState::Join)
	})?;

	let event = pdu_json(event_id!("$renamed"), room, creator, "m.room.member", &content);
	let event = with_state_key(event, member);
	let pdu: PduEvent = from_value(event.clone())?;
	let json: CanonicalJsonObject = from_value(event)?;
	let state = services.state.prepare_local_state(&pdu).await?;

	services
		.timeline
		.append_local_pdu(&pdu, json, once(pdu.event_id.as_ref()), state, &state_lock)
		.await?;

	let stored = services
		.timeline
		.get_pdu_json(&pdu.event_id)
		.await?;

	let unsigned = to_value(&stored)?["unsigned"].clone();
	let position = services
		.state_cache
		.get_joined_count(room, creator)
		.await?;

	assert_eq!(unsigned["replaces_state"], join_id.as_str(), "the join it replaces");
	assert_eq!(unsigned["prev_sender"], member, "and its sender");
	assert_eq!(unsigned["prev_content"]["membership"], "join", "and its content");
	assert_eq!(position, joined, "the join's position kept");

	Ok(())
}

/// A local event over an unreadable state pointer refuses, writing nothing:
/// the pointer, the events' associations and the room's snapshots stay.
///
/// Read as absent, the pointer gave a state event a one-entry state over the
/// room and a message a panic.
#[tokio::test]
async fn a_local_event_over_an_unreadable_pointer_writes_nothing() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, creator) = (room_id!("!unreadable:localhost"), user_id!("@creator:localhost"));
	let state_lock = services.state.mutex.lock(room).await;

	invite_only(services, room, creator, &state_lock).await?;

	let topic = PduBuilder::state("", &RoomTopicEventContent::new("refused".into()));
	let message = PduBuilder::timeline(&RoomMessageEventContent::text_plain("refused"));
	let timeline = &services.timeline;
	let (topic, _) = timeline
		.build_pdu(topic, creator, room, &state_lock)
		.await?;

	let (message, _) = timeline
		.build_pdu(message, creator, room, &state_lock)
		.await?;

	let state_rows = state_row_counts(services).await;

	services.db["roomid_shortstatehash"].insert(room, b"bad");

	let unreadable = services
		.state
		.get_room_shortstatehash(room)
		.await
		.expect_err("the pointer unreadable")
		.to_string();

	for pdu in [&topic, &message] {
		let prepared = services.state.prepare_local_state(pdu).await;

		assert!(
			prepared.is_err_and(|error| error.to_string() == unreadable),
			"the read's own error refuses the event, not the room's absent state"
		);

		assert!(
			services
				.state
				.pdu_shortstatehash(&pdu.event_id)
				.await
				.is_not_found(),
			"no association"
		);
	}

	assert_eq!(
		services.db["roomid_shortstatehash"].get_blocking(room.as_bytes())?[..],
		b"bad"[..],
		"the pointer as it was"
	);

	assert_eq!(state_row_counts(services).await, state_rows, "no snapshot added");

	Ok(())
}

/// A room without state refuses a local event other than its create event.
///
/// Preparing a topic event for it leaves the room's pointer absent and its
/// snapshot count unchanged.
#[tokio::test]
async fn a_room_without_state_refuses_all_but_its_create() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, creator) = (room_id!("!stateless:localhost"), user_id!("@creator:localhost"));
	let state_lock = services.state.mutex.lock(room).await;

	invite_only(services, room, creator, &state_lock).await?;

	let topic = PduBuilder::state("", &RoomTopicEventContent::new("refused".into()));
	let (pdu, _) = services
		.timeline
		.build_pdu(topic, creator, room, &state_lock)
		.await?;

	let state_rows = state_row_counts(services).await;

	services.db["roomid_shortstatehash"].remove(room);

	let prepared = services.state.prepare_local_state(&pdu).await;

	assert!(prepared.is_err(), "the state event refused");
	assert!(
		services
			.state
			.get_room_shortstatehash(room)
			.await
			.is_not_found(),
		"no pointer written"
	);

	assert_eq!(state_row_counts(services).await, state_rows, "no snapshot added");

	Ok(())
}

/// Appends an event that changes the room's state, as `in_one_write` does.
///
/// Such an event writes the room's pointer and a delta, so the probes of both
/// must have read its mapping.
async fn changed_in_one_write(
	services: &Arc<Services>,
	room: &RoomId,
	builder: PduBuilder,
	sender: &UserId,
	state_lock: &RoomMutexGuard,
) -> Result<(Option<ShortStateHash>, Seen)> {
	let Written { before, seen, pointer_probe, delta_probe } =
		in_one_write(services, room, builder, sender, state_lock).await?;

	assert_eq!(pointer_probe.readable.get(), Some(&true), "its mapping with the pointer");
	assert_eq!(delta_probe.readable.get(), Some(&true), "its mapping with its delta");

	let retired = seen
		.pointer
		.is_some_and(|pointer| services.globals.count_retired(pointer));

	assert!(retired, "the snapshot's count retired once the write is done");

	Ok((before, seen))
}

/// Builds an event from `builder` as `sender`, prepares its state and appends
/// it with probes on its state rows and its mapping.
///
/// The association's row is watched when the room held a snapshot to
/// associate. The pointer's and the delta's probes are returned for the caller
/// to check, since an event that keeps the snapshot need not write them.
async fn in_one_write(
	services: &Arc<Services>,
	room: &RoomId,
	builder: PduBuilder,
	sender: &UserId,
	state_lock: &RoomMutexGuard,
) -> Result<Written> {
	let before = services
		.state
		.get_room_shortstatehash(room)
		.await
		.ok();

	let (pdu, json) = services
		.timeline
		.build_pdu(builder, sender, room, state_lock)
		.await?;

	let state = services.state.prepare_local_state(&pdu).await?;
	let shorteventid = services
		.short
		.get_shorteventid(&pdu.event_id)
		.await?;

	let row =
		before.map(|_| ("shorteventid_shortstatehash", shorteventid.to_be_bytes().to_vec()));

	// The delta's key is the hash its write takes, so the whole map is watched;
	// nothing else writes to it meanwhile.
	let changed =
		[("roomid_shortstatehash", room.as_bytes().to_vec()), (handle_map(), Vec::new())];

	let rows = row.as_slice();
	let (probes, armed) = mapping_probes(services, &pdu.event_id, rows);
	let (changed_probes, changed_armed) = mapping_probes(services, &pdu.event_id, &changed);
	let mapping = [("eventid_pduid", KeyBuf::from_slice(pdu.event_id.as_bytes()))];
	let room = room.to_owned();
	let append = services
		.timeline
		.append_local_pdu(&pdu, json, once(pdu.event_id.as_ref()), state, state_lock)
		.map_ok(drop)
		.boxed(); // size firewall

	let read = move |services: &Services| {
		let pointer = state_pointer(services, &room);
		let row = event_state(services, shorteventid);
		let delta = pointer.is_some_and(|pointer| {
			services.db[handle_map()]
				.get_blocking(&pointer.to_be_bytes())
				.is_ok()
		});

		let unretired = pointer.is_some_and(|pointer| {
			let globals = &services.globals;

			globals.current_count() < pointer && !globals.count_retired(pointer)
		});

		Seen { pointer, row, delta, unretired }
	};

	let seen = one_write(services, &mapping, append, read).await?;

	drop((armed, changed_armed));
	assert_mapped(rows, &probes);

	let seen = seen[0].expect("the event's mapping never notified");
	let (pointer_probe, delta_probe) = changed_probes
		.into_iter()
		.collect_tuple()
		.expect("a probe for each row");

	Ok(Written { before, seen, pointer_probe, delta_probe })
}
