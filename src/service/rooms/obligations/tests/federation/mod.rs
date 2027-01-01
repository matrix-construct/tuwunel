//! A federation record queues its event for the servers its audience names, in
//! the room state the record names.
//!
//! The run reads the room's servers before it stages anything, so a failed read
//! queues nothing, and it wakes each server's sender once its commit lands. A
//! record naming no state reads the servers as they are when it runs. A room's
//! deletion hands its outstanding records off before the purge.

mod state;

use std::sync::atomic::Ordering;

use futures::{FutureExt, TryStreamExt, future::join};
use ruma::{
	OwnedServerName, RoomId, ServerName, UserId,
	events::room::member::{MembershipState, RoomMemberEventContent},
	room_id, server_name, user_id,
};
use serde_json::json;
use tuwunel_core::{
	Result,
	config::Figment,
	itertools::Itertools,
	utils::{TryReadyExt, str_from_bytes},
};
use tuwunel_matrix::pdu::{PduBuilder, RawPduId};

use super::{
	super::{
		Effect,
		key::{Audience, Key, audience, encode, lane, park, tag, unpark},
		runner::{Held, Outcome},
	},
	Exit, early, normal, store_pdu,
	worker::{
		crash_at, event_at, outstanding, ran, reached_commit, retired, step_parked, with_worker,
	},
};
use crate::{
	Services,
	sending::{Destination, SendingEvent},
	test_utils::{
		fixture, invite, pdu_json, phased_fixture, released_after, set_membership, state_pointer,
		with_state_key,
	},
};

/// A short id no room the server creates in a test reaches.
const SHORT_ROOM_ID: u64 = 1 << 41;

#[tokio::test]
async fn a_record_queues_its_event_for_its_audience() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!federation:localhost");
	let members = [user_id!("@a:a.test"), user_id!("@b:b.test"), user_id!("@here:localhost")];

	join_members(services, room, &members).await?;

	let room_only = normal(SHORT_ROOM_ID, retired(services));
	let with_target = normal(SHORT_ROOM_ID, retired(services));

	seed_ban(services, room, room_only, user_id!("@banned:c.test"), Audience::Room)?;
	seed_ban(services, room, with_target, user_id!("@banned:c.test"), Audience::RoomAndTarget)?;

	for id in [room_only, with_target] {
		assert_eq!(
			step(services, id).await,
			Outcome::Handled(record_key(id)),
			"each record runs"
		);
	}

	assert_eq!(
		queued(services, room_only).await?,
		servers(&[server_name!("a.test"), server_name!("b.test")]),
		"the room's servers, ours left out"
	);

	assert_eq!(
		queued(services, with_target).await?,
		servers(&[server_name!("a.test"), server_name!("b.test"), server_name!("c.test")]),
		"and the banned member's server"
	);

	assert_eq!(
		queued_rows(services, with_target).await?,
		(3, true),
		"each row a PDU's, its value empty"
	);

	assert_eq!(
		dispatched(services),
		[
			(server_name!("a.test").to_owned(), room_only),
			(server_name!("a.test").to_owned(), with_target),
			(server_name!("b.test").to_owned(), room_only),
			(server_name!("b.test").to_owned(), with_target),
			(server_name!("c.test").to_owned(), with_target),
		],
		"each row wakes its server's sender"
	);

	assert!(outstanding(services).await?.is_empty(), "both records are gone");

	Ok(())
}

#[tokio::test]
async fn a_failed_read_of_the_rooms_servers_queues_nothing() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!federation:localhost");

	join_members(services, room, &[user_id!("@a:a.test"), user_id!("@b:b.test")]).await?;

	let id = normal(SHORT_ROOM_ID, retired(services));
	let key = record_key(id);

	// A server name no read decodes, sorting after both servers.
	let unreadable = [room.as_bytes(), &[0xFF], b"bad server"].concat();

	seed_ban(services, room, id, user_id!("@banned:c.test"), Audience::Room)?;
	services.db["roomserverids"].insert(&unreadable, b"");

	assert_eq!(step(services, id).await, Outcome::Handled(key.clone()), "the failed run parks");
	assert!(queued(services, id).await?.is_empty(), "queueing the event for no server");
	assert!(dispatched(services).is_empty(), "and waking no sender");
	assert!(outstanding(services).await?.is_empty(), "its record left the lane");

	assert_keeps(services, id, &[0]).await;

	services.db["roomserverids"].remove(&unreadable);
	services.db["roomeffectpdu_parked"].insert(&key, park(0, 1, &[0]));
	services
		.obligations
		.try_run(Held::Parked, Effect::Federation, &id, &key)
		.await?;

	assert_eq!(
		queued(services, id).await?,
		servers(&[server_name!("a.test"), server_name!("b.test")]),
		"its retry queues the event for every server"
	);

	assert_eq!(dispatched(services).len(), 2, "waking both senders");
	assert!(
		services.db["roomeffectpdu_parked"]
			.get(&key)
			.await
			.is_err(),
		"and deletes the parked record"
	);

	Ok(())
}

#[tokio::test]
async fn a_record_naming_no_state_reads_the_servers_as_it_runs() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!federation:localhost");

	join_members(services, room, &[user_id!("@a:a.test"), user_id!("@b:b.test")]).await?;

	let id = normal(SHORT_ROOM_ID, retired(services));

	seed_ban(services, room, id, user_id!("@banned:c.test"), Audience::Room)?;

	let meanwhile = change_servers(services, room).boxed(); // size firewall
	let (outcome, changed) = step_parked(services, lane(&record_key(id)), meanwhile).await;

	changed?;
	assert_eq!(outcome, Outcome::Handled(record_key(id)));
	assert_eq!(
		queued(services, id).await?,
		servers(&[server_name!("a.test"), server_name!("c.test")]),
		"a server joining before the run receives the event, and one leaving does not"
	);

	Ok(())
}

#[tokio::test]
async fn a_target_already_in_the_room_is_queued_once() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!federation:localhost");
	let id = normal(SHORT_ROOM_ID, retired(services));

	join_members(services, room, &[user_id!("@a:a.test"), user_id!("@b:b.test")]).await?;
	seed_ban(services, room, id, user_id!("@banned:a.test"), Audience::RoomAndTarget)?;

	assert_eq!(step(services, id).await, Outcome::Handled(record_key(id)), "the record runs");
	assert_eq!(
		queued(services, id).await?,
		servers(&[server_name!("a.test"), server_name!("b.test")]),
		"the banned member's server, joined already, keeps its one row"
	);

	assert_eq!(
		dispatched(services),
		[(server_name!("a.test").to_owned(), id), (server_name!("b.test").to_owned(), id)],
		"and its sender is woken once"
	);

	Ok(())
}

#[tokio::test]
async fn a_record_whose_event_is_gone_queues_nothing() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!federation:localhost");
	let id = normal(SHORT_ROOM_ID, retired(services));

	join_members(services, room, &[user_id!("@a:a.test")]).await?;
	services.db["roomeffectpdu_obligation"].insert(&record_key(id), [u8::from(Audience::Room)]);

	assert_eq!(step(services, id).await, Outcome::Handled(record_key(id)), "the record runs");
	assert!(queued(services, id).await?.is_empty(), "queueing nothing");
	assert!(dispatched(services).is_empty(), "waking no sender");
	assert!(outstanding(services).await?.is_empty(), "and its record is gone");

	Ok(())
}

#[tokio::test]
async fn room_deletion_hands_off_its_federation_records_first() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!federation:localhost");

	set_membership(services, room, user_id!("@a:a.test"), MembershipState::Join).await?;

	let outstanding_id = normal(SHORT_ROOM_ID, retired(services));
	let parked_id = normal(SHORT_ROOM_ID, retired(services));

	seed_ban(services, room, outstanding_id, user_id!("@banned:c.test"), Audience::Room)?;
	seed_ban(services, room, parked_id, user_id!("@banned:c.test"), Audience::Room)?;

	let parked_key = record_key(parked_id);

	services.db["roomeffectpdu_obligation"].remove(&parked_key);
	services.db["roomeffectpdu_parked"].insert(&parked_key, park(u64::MAX, 1, &[0]));
	services.obligations.delete_room(room).await?;

	assert_eq!(
		queued(services, outstanding_id).await?,
		servers(&[server_name!("a.test")]),
		"an outstanding record reaches the queue before the purge"
	);

	assert!(queued(services, parked_id).await?.is_empty(), "a parked one is swept");
	assert_eq!(
		dispatched(services),
		[(server_name!("a.test").to_owned(), outstanding_id)],
		"waking the handed-off row's sender"
	);

	assert!(outstanding(services).await?.is_empty(), "no record is left outstanding");
	assert!(
		services.db["roomeffectpdu_parked"]
			.get(&parked_key)
			.await
			.is_err(),
		"or parked"
	);

	Ok(())
}

#[tokio::test]
async fn room_deletion_waits_for_a_held_run() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!federation:localhost");
	let id = normal(SHORT_ROOM_ID, retired(services));

	set_membership(services, room, user_id!("@a:a.test"), MembershipState::Join).await?;
	seed_ban(services, room, id, user_id!("@banned:c.test"), Audience::Room)?;

	let commit = services.obligations.hooks.commit.lock().await;
	let deletion = async {
		reached_commit(services).await;

		assert!(queued(services, id).await?.is_empty(), "the held run has queued nothing");
		assert!(dispatched(services).is_empty(), "nor woken a sender before its commit");

		released_after(commit, async {}, services.obligations.delete_room(room)).await
	};

	let (outcome, deleted) = join(step(services, id), deletion).await;

	deleted?;
	assert_eq!(outcome, Outcome::Handled(record_key(id)), "the held run commits");
	assert_eq!(
		queued(services, id).await?,
		servers(&[server_name!("a.test")]),
		"its rows outlive the deletion"
	);

	assert_eq!(
		dispatched(services),
		[(server_name!("a.test").to_owned(), id)],
		"each row woken once, the handoff finding the record gone"
	);

	assert!(outstanding(services).await?.is_empty(), "no record is left outstanding");
	assert!(
		services.db["roomeffectpdu_parked"]
			.get(&record_key(id))
			.await
			.is_err(),
		"or parked"
	);

	Ok(())
}

#[tokio::test]
async fn a_failed_handoff_is_swept() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!federation:localhost");
	let id = normal(SHORT_ROOM_ID, retired(services));

	set_membership(services, room, user_id!("@a:a.test"), MembershipState::Join).await?;
	seed_ban(services, room, id, user_id!("@banned:c.test"), Audience::Room)?;

	services
		.obligations
		.hooks
		.failing
		.store(1, Ordering::Relaxed);

	services.obligations.delete_room(room).await?;

	assert!(queued(services, id).await?.is_empty(), "the failed run queues nothing");
	assert!(dispatched(services).is_empty(), "wakes no sender");
	assert!(outstanding(services).await?.is_empty(), "and leaves no record outstanding");
	assert!(
		services.db["roomeffectpdu_parked"]
			.get(&record_key(id))
			.await
			.is_err(),
		"or parked"
	);

	Ok(())
}

#[tokio::test]
async fn a_crash_before_the_run_leaves_the_handoff_to_the_restart() -> Result {
	let Some((phase, fixture)) = phased_fixture(2, |_| Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!federation:localhost");

	if phase == 0 {
		let id = normal(SHORT_ROOM_ID, retired(services));

		set_membership(services, room, user_id!("@a:a.test"), MembershipState::Join).await?;
		seed_ban(services, room, id, user_id!("@banned:c.test"), Audience::Room)?;

		return crash_at(services, Exit::Before).await;
	}

	let records = outstanding(services).await?;

	assert_eq!(records.len(), 1, "the record outlives a crash before its commit");
	assert!(queued(services, records[0]).await?.is_empty(), "with nothing queued");

	let runs = with_worker(services, ran(services, 1)).await;

	assert_eq!(runs, records, "the restart runs it");
	assert_eq!(
		queued(services, records[0]).await?,
		servers(&[server_name!("a.test")]),
		"and queues the event"
	);

	Ok(())
}

#[tokio::test]
async fn the_event_is_durable_before_its_rows_are_visible() -> Result {
	let Some((phase, fixture)) = phased_fixture(2, |_| Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!federation:localhost");

	if phase == 0 {
		set_membership(services, room, user_id!("@a:a.test"), MembershipState::Join).await?;

		let _cork = services.db.cork();
		let id = normal(SHORT_ROOM_ID, retired(services));

		seed_ban(services, room, id, user_id!("@banned:c.test"), Audience::Room)?;

		return crash_at(services, Exit::Written).await;
	}

	let records = outstanding(services).await?;

	assert_eq!(records.len(), 1, "the record, written under a cork, survives the run's write");
	assert!(
		services
			.timeline
			.pdu_exists(&event_at(records[0]))
			.await,
		"as does its event"
	);
	assert!(
		queued(services, records[0]).await?.is_empty(),
		"though the rows written after the flush are lost"
	);

	let runs = with_worker(services, ran(services, 1)).await;

	assert_eq!(runs, records, "the restart runs it again");
	assert_eq!(
		queued(services, records[0]).await?,
		servers(&[server_name!("a.test")]),
		"and queues the event"
	);

	Ok(())
}

#[tokio::test]
async fn a_local_ban_reaches_the_rooms_servers_and_the_banned_users_server() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!banned:localhost");
	let creator = user_id!("@creator:localhost");
	let banned = user_id!("@banned:c.test");

	invite(services, room, creator, user_id!("@member:localhost")).await?;
	join_members(services, room, &[user_id!("@a:a.test"), user_id!("@b:b.test")]).await?;

	let content = RoomMemberEventContent::new(MembershipState::Ban);
	let ban = PduBuilder::state(banned.as_str(), &content);
	let state_lock = services.state.mutex.lock(room).await;
	let sent = services
		.timeline
		.build_and_append_pdu(ban, creator, room, &state_lock)
		.await?;

	drop(state_lock);

	let id = services.timeline.get_pdu_id(&sent).await?;
	let value = services.db["roomeffectpdu_obligation"]
		.get(&record_key(id))
		.await?;

	assert_eq!(
		audience(&value),
		(Audience::RoomAndTarget, state_pointer(services, room)),
		"the ban's write stages its record for the room and the target, in the state it leaves"
	);

	assert!(queued(services, id).await?.is_empty(), "and queues nothing itself");

	// The room's four creating events stage records of their own, run first.
	let runs = with_worker(services, ran(services, 5)).await;
	let expected =
		servers(&[server_name!("a.test"), server_name!("b.test"), server_name!("c.test")]);

	assert!(runs.contains(&id), "the runner hands the ban off");
	assert_eq!(queued(services, id).await?, expected, "to the room's servers and the target's");
	assert_eq!(early(services), 0, "woken once the ban's count retired");

	Ok(())
}

#[tokio::test]
async fn a_scheduled_record_is_hinted_after_its_commit() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!federation:localhost");
	let id = normal(SHORT_ROOM_ID, retired(services));

	set_membership(services, room, user_id!("@a:a.test"), MembershipState::Join).await?;
	seed_ban(services, room, id, user_id!("@banned:c.test"), Audience::Room)?;
	services.db["roomeffectpdu_obligation"].remove(&record_key(id));
	map_room(services, room);

	let scheduled = services
		.obligations
		.schedule_federation(room, &event_at(id), &id)
		.await;

	assert!(scheduled.is_ok(), "a room without state schedules its event");

	let value = services.db["roomeffectpdu_obligation"]
		.get(&record_key(id))
		.await?;

	assert_eq!(*value, [0], "the schedule stages a record for its servers, naming no state");
	assert_eq!(services.obligations.unwritten_hints(), 0, "hinted once it committed");
	assert_eq!(step(services, id).await, Outcome::Handled(record_key(id)), "and run");
	assert_eq!(
		queued(services, id).await?,
		servers(&[server_name!("a.test")]),
		"for them alone"
	);

	Ok(())
}

#[tokio::test]
async fn a_schedule_during_a_run_waits_and_is_run_again() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!federation:localhost");
	let id = normal(SHORT_ROOM_ID, retired(services));
	let event = event_at(id);

	set_membership(services, room, user_id!("@a:a.test"), MembershipState::Join).await?;
	seed_ban(services, room, id, user_id!("@banned:c.test"), Audience::Room)?;

	map_room(services, room);

	let commit = services.obligations.hooks.commit.lock().await;
	let retry = async {
		reached_commit(services).await;

		let schedule = services
			.obligations
			.schedule_federation(room, &event, &id);

		released_after(commit, async {}, schedule).await
	};

	let (outcome, scheduled) = join(step(services, id), retry).await;

	scheduled?;
	assert_eq!(outcome, Outcome::Handled(record_key(id)), "the held run commits first");
	assert_eq!(outstanding(services).await?, [id], "the retry's record outlives its delete");
	assert_eq!(step(services, id).await, Outcome::Handled(record_key(id)), "and runs again");
	assert_eq!(
		dispatched(services),
		[(server_name!("a.test").to_owned(), id), (server_name!("a.test").to_owned(), id)],
		"each run waking the room's server"
	);

	Ok(())
}

/// Stores a ban of `target` at `id` in `room`, and its federation record naming
/// `audience`.
///
/// The event and the record share `id`, so the record runs on that event.
fn seed_ban(
	services: &Services,
	room: &RoomId,
	id: RawPduId,
	target: &UserId,
	audience: Audience,
) -> Result {
	let event = event_at(id);
	let sender = user_id!("@admin:localhost");
	let content = json!({"membership": "ban"});
	let pdu = pdu_json(&event, room, sender, "m.room.member", &content);

	store_pdu(services, room, &event, id, &with_state_key(pdu, target.as_str()))?;
	services.db["roomeffectpdu_obligation"].insert(&record_key(id), [u8::from(audience)]);

	Ok(())
}

async fn change_servers(services: &Services, room: &RoomId) -> Result {
	let joined = user_id!("@c:c.test");
	let left = user_id!("@b:b.test");

	set_membership(services, room, joined, MembershipState::Join).await?;
	set_membership(services, room, left, MembershipState::Leave).await
}

async fn join_members(services: &Services, room: &RoomId, users: &[&UserId]) -> Result {
	for user in users {
		set_membership(services, room, user, MembershipState::Join).await?;
	}

	Ok(())
}

/// Takes one step of the federation lane of the record at `id`, from its head.
async fn step(services: &Services, id: RawPduId) -> Outcome {
	let lane = lane(&record_key(id));

	services
		.obligations
		.step(lane, lane.head())
		.await
		.1
}

/// Asserts that the record at `id` is parked, keeping `value` behind its head.
///
/// One that is absent or cannot be read fails as one holding another value does.
#[tracing::instrument(level = "debug", skip_all)]
async fn assert_keeps(services: &Services, id: RawPduId, value: &[u8]) {
	let parked = services.db["roomeffectpdu_parked"]
		.get(&record_key(id))
		.map(Result::ok)
		.await;

	let kept = parked.as_deref().map(|parked| unpark(parked).2);

	assert_eq!(kept, Some(value), "its record parked, keeping its value");
}

/// Maps `room` to the short ID the seeded events of these tests carry.
///
/// A schedule refuses an event of a room the short ID is not mapped to.
fn map_room(services: &Services, room: &RoomId) {
	services.db["roomid_shortroomid"].insert(room, SHORT_ROOM_ID.to_be_bytes());
}

fn record_key(id: RawPduId) -> Key { encode(&id, tag::FEDERATION) }

/// Returns the servers whose queues hold a row for the event at `id`, in key
/// order.
async fn queued(services: &Services, id: RawPduId) -> Result<Vec<OwnedServerName>> {
	services.db["servernameevent_data"]
		.raw_keys()
		.ready_try_filter_map(|key| Ok(queued_server(key, id)))
		.try_collect()
		.await
}

/// Returns the server a queue row's key names, when the row holds the event at
/// `id`.
fn queued_server(key: &[u8], id: RawPduId) -> Option<OwnedServerName> {
	key.strip_suffix(id.as_bytes())
		.and_then(|server| server.strip_suffix(&[0xFF]))
		.and_then(|server| str_from_bytes(server).ok())
		.and_then(|server| ServerName::parse(server).ok())
}

/// Counts the queue rows holding the event at `id`, with whether every one's
/// value is empty.
///
/// A PDU's row has an empty value; the sender reads any other as an EDU's.
async fn queued_rows(services: &Services, id: RawPduId) -> Result<(usize, bool)> {
	services.db["servernameevent_data"]
		.raw_stream()
		.ready_try_fold((0_usize, true), |(count, empty), (key, value)| {
			Ok(match queued_server(key, id) {
				| None => (count, empty),
				| Some(_) => (count.saturating_add(1), empty && value.is_empty()),
			})
		})
		.await
}

/// Returns the sender wakes dispatched since the last call, as servers and
/// events, sorted.
///
/// Reading drains the sender's channels, so a second call sees only later
/// wakes.
fn dispatched(services: &Services) -> Vec<(OwnedServerName, RawPduId)> {
	services
		.sending
		.take_dispatched()
		.filter_map(|wake| match wake {
			| (Destination::Federation(server), SendingEvent::Pdu(id)) => Some((server, id)),
			| _ => None,
		})
		.sorted_by(|(a, a_id), (b, b_id)| (a, a_id.as_bytes()).cmp(&(b, b_id.as_bytes())))
		.collect()
}

fn servers(names: &[&ServerName]) -> Vec<OwnedServerName> {
	names
		.iter()
		.copied()
		.map(ToOwned::to_owned)
		.collect()
}
