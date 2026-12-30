//! A local event's state commits in the event's own write.
//!
//! Each state row's probe reads the event's mapping when the row first
//! notifies, so a row written ahead of the event fails it. A probe on the
//! event's mapping reads the rows when the event's write first notifies, so a
//! row written after the event is missing there and fails that probe.

mod crash;

use std::{
	iter::once,
	pin::pin,
	sync::{Arc, OnceLock},
	task::Wake,
};

use futures::StreamExt;
use ruma::{
	CanonicalJsonObject, OwnedRoomId, RoomId, RoomVersionId, UserId, event_id,
	events::{
		StateEventType,
		room::{
			create::RoomCreateEventContent,
			member::{MembershipState, RoomMemberEventContent},
			message::RoomMessageEventContent,
			name::RoomNameEventContent,
			topic::RoomTopicEventContent,
		},
	},
	room_id, user_id,
};
use serde_json::{from_value, to_value};
use tuwunel_core::{
	Result,
	config::Figment,
	utils::{result::NotFound, u64_from_bytes},
};
use tuwunel_matrix::pdu::{PduBuilder, PduEvent};

use super::{
	RoomMutexGuard,
	at_write::{Mapped, Probe, arm_watcher, assert_mapped, mapping_probes},
};
use crate::{
	Services,
	rooms::short::{ShortEventId, ShortStateHash},
	test_utils::{fixture, invite_only, pdu_json, with_state_key},
};

#[derive(Clone, Debug, Default)]
struct Seen {
	/// The room's state pointer.
	pointer: Option<ShortStateHash>,

	/// The event's association with the state before it.
	association: Option<ShortStateHash>,

	/// Whether a delta is stored under the pointer's snapshot.
	delta: bool,

	/// Whether the pointer's snapshot's count is still unretired.
	unretired: bool,
}

struct AtMapping {
	services: Arc<Services>,
	room: OwnedRoomId,
	shorteventid: ShortEventId,
	seen: OnceLock<Seen>,
}

/// What the probes observed before and during an event's write.
///
/// `before` is the room's pointer read ahead of the append; `seen` holds the
/// rows as the event's mapping first notified.
struct Written {
	before: Option<ShortStateHash>,
	seen: Seen,
	delta_probe: Probe<Mapped>,
}

/// A state event that changes the room's state commits its state in its write.
///
/// Its association, its snapshot's delta and the room's pointer land with the
/// event, the new snapshot's count still unretired there.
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
	let Written { before, seen, delta_probe } =
		in_one_write(services, room, topic, creator, &state_lock).await?;

	assert!(before.is_some(), "the room held a snapshot");
	assert_eq!(delta_probe.readable.get(), Some(&true), "its mapping with its delta");
	assert_eq!(seen.association, before, "the event with the state before it");
	assert_ne!(seen.pointer, before, "the room's new snapshot installed");
	assert!(seen.delta, "with its delta");
	assert!(seen.unretired, "its count unretired through the write");

	Ok(())
}

/// A room's create event commits its snapshot and the room's pointer in its
/// write.
///
/// The snapshot is a whole state with no parent, and there is no association,
/// there being no state before the create.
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
	let Written { before, seen, delta_probe } =
		in_one_write(services, room, create, creator, &state_lock).await?;

	let Some(pointer) = seen.pointer else {
		panic!("the room's snapshot installed with the create");
	};

	let diff = services
		.state_compressor
		.get_statediff(pointer)
		.await?;

	assert_eq!(before, None, "the room held no snapshot");
	assert_eq!(delta_probe.readable.get(), Some(&true), "its mapping with its delta");
	assert_eq!(seen.association, None, "no state before the create");
	assert!(seen.delta && seen.unretired, "its delta with its count unretired");
	assert_eq!(diff.parent, None, "a whole state");
	assert_eq!(diff.added.len(), 1, "of the create alone");

	Ok(())
}

/// A message keeps the room's snapshot.
///
/// Its write commits its association with that snapshot and no delta.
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
	let Written { before, seen, delta_probe } =
		in_one_write(services, room, message, creator, &state_lock).await?;

	assert!(before.is_some(), "the room held a snapshot");
	assert_eq!(delta_probe.readable.get(), None, "no delta written");
	assert_eq!(seen.association, before, "the event with the room's snapshot");
	assert_eq!(seen.pointer, before, "which stays the room's");
	assert!(!seen.unretired, "a snapshot whose count retired long before");

	Ok(())
}

/// A state event already its key's entry keeps the room's snapshot.
///
/// It stages its association alone and takes no count.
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

	let (txn, staged) =
		services
			.state
			.stage_local_state(services.db.txn(), state, &state_lock)?;

	drop(txn);
	assert_eq!(staged.shortstatehash, pointer, "installing the room's snapshot");
	assert!(staged.count.is_none(), "with no count taken");

	Ok(())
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

	let snapshots = snapshot_count(services).await;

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

	assert_eq!(snapshot_count(services).await, snapshots, "no snapshot added");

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

	let snapshots = snapshot_count(services).await;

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

	assert_eq!(snapshot_count(services).await, snapshots, "no snapshot added");

	Ok(())
}

/// A local event's state prepared on a given snapshot is laid out on it, not
/// on the room's current state.
///
/// The room's pointer is moved back off the snapshot holding its name, so only
/// a topic laid out on that snapshot keeps the name. With no pointer at all, as
/// on a first remote join, a state event prepares a new snapshot on a given one
/// where the room's own read refuses it.
#[tokio::test]
async fn a_local_state_prepared_on_a_snapshot_reads_that_snapshot() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, creator) = (room_id!("!snapshot:localhost"), user_id!("@creator:localhost"));
	let state_lock = services.state.mutex.lock(room).await;

	invite_only(services, room, creator, &state_lock).await?;

	let unnamed = services
		.state
		.get_room_shortstatehash(room)
		.await?;

	let name = PduBuilder::state("", &RoomNameEventContent::new("named".into()));
	let name_id = services
		.timeline
		.build_and_append_pdu(name, creator, room, &state_lock)
		.await?;

	let named = services
		.state
		.get_room_shortstatehash(room)
		.await?;

	let topic = PduBuilder::state("", &RoomTopicEventContent::new("topic".into()));
	let (pdu, json) = services
		.timeline
		.build_pdu(topic, creator, room, &state_lock)
		.await?;

	services
		.state
		.set_room_state(room, unnamed, &state_lock);

	let state = services
		.state
		.prepare_local_state_on(&pdu, named)
		.await?;

	services
		.timeline
		.append_local_pdu(&pdu, json, once(pdu.event_id.as_ref()), state, &state_lock)
		.await?;

	let accessor = &services.state_accessor;
	let after = services
		.state
		.get_room_shortstatehash(room)
		.await?;

	let association = services
		.state
		.pdu_shortstatehash(&pdu.event_id)
		.await?;

	let kept_name = accessor
		.state_get_id(after, &StateEventType::RoomName, "")
		.await?;

	let topic_id = accessor
		.state_get_id(after, &StateEventType::RoomTopic, "")
		.await?;

	assert_eq!(association, named, "the topic with the snapshot it was prepared on");
	assert_eq!(kept_name, name_id, "whose name the new snapshot keeps");
	assert_eq!(topic_id, pdu.event_id, "beside the topic");

	let retopic = PduBuilder::state("", &RoomTopicEventContent::new("retopic".into()));
	let (retopic, _) = services
		.timeline
		.build_pdu(retopic, creator, room, &state_lock)
		.await?;

	services.db["roomid_shortstatehash"].remove(room);

	let refused = services.state.prepare_local_state(&retopic).await;
	let prepared = services
		.state
		.prepare_local_state_on(&retopic, after)
		.await?;

	assert!(refused.is_err(), "the room's own read refuses a stateless room");
	assert_eq!(prepared.before(), Some(after), "the given snapshot does not");
	assert!(prepared.changes_state(), "and lays out a new snapshot on it");

	Ok(())
}

/// Builds an event from `builder` as `sender`, prepares its state and appends
/// it with probes on its state rows and its mapping.
///
/// The association's row is watched when the room held a snapshot to
/// associate. The delta's probe is returned for the caller to check, since an
/// event that keeps the snapshot writes none.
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

	let association = ("shorteventid_shortstatehash", shorteventid.to_be_bytes().to_vec());
	let pointer = ("roomid_shortstatehash", room.as_bytes().to_vec());
	let rows: Vec<_> = before
		.and(Some(association))
		.into_iter()
		.chain(once(pointer))
		.collect();

	// The delta's key is the hash its write takes, so the whole map is watched;
	// nothing else writes to it meanwhile.
	let delta = [("shortstatehash_statediff", Vec::new())];
	let (probes, armed) = mapping_probes(services, &pdu.event_id, &rows);
	let (delta_probes, delta_armed) = mapping_probes(services, &pdu.event_id, &delta);
	let probe = Arc::new(AtMapping {
		services: services.clone(),
		room: room.to_owned(),
		shorteventid,
		seen: OnceLock::new(),
	});

	let mapped = pin!(services.db["eventid_pduid"].watch_raw_prefix_once(&pdu.event_id));

	arm_watcher(mapped, &probe);

	services
		.timeline
		.append_local_pdu(&pdu, json, once(pdu.event_id.as_ref()), state, state_lock)
		.await?;

	drop((armed, delta_armed));
	assert_mapped(&rows, &probes);

	let seen = probe.seen.get().cloned().unwrap_or_default();
	let delta_probe = delta_probes
		.into_iter()
		.next()
		.expect("one delta probe");

	Ok(Written { before, seen, delta_probe })
}

/// Counts the stored snapshot deltas, one per snapshot.
///
/// A delta written with no pointer reaching it still adds one, so a count
/// unchanged shows no snapshot was stored.
async fn snapshot_count(services: &Services) -> usize {
	services.db["shortstatehash_statediff"]
		.raw_keys()
		.count()
		.await
}

impl Wake for AtMapping {
	fn wake(self: Arc<Self>) { self.wake_by_ref(); }

	fn wake_by_ref(self: &Arc<Self>) {
		let Self { services, room, shorteventid, .. } = &**self;
		let read = |map: &str, key: &[u8]| -> Option<ShortStateHash> {
			let value = services.db[map].get_blocking(key).ok()?;

			u64_from_bytes(&value).ok()
		};

		let pointer = read("roomid_shortstatehash", room.as_bytes());
		let association = read("shorteventid_shortstatehash", &shorteventid.to_be_bytes());
		let delta = pointer.is_some_and(|pointer| {
			services.db["shortstatehash_statediff"]
				.get_blocking(&pointer.to_be_bytes())
				.is_ok()
		});

		let unretired = pointer.is_some_and(|pointer| services.globals.current_count() < pointer);
		let seen = Seen { pointer, association, delta, unretired };

		self.seen.set(seen).ok();
	}
}
