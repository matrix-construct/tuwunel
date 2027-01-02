mod adoption;
mod appservice;
mod failures;
mod federation;
mod search;
mod table;
mod worker;

use std::{
	process::exit,
	sync::{
		Arc, OnceLock,
		atomic::{AtomicBool, AtomicUsize, Ordering},
	},
	time::Duration,
};

use futures::TryStreamExt;
use loole::Receiver;
use ruma::{
	EventId, OwnedEventId, OwnedRoomId, RoomId, RoomVersionId, UserId, event_id, room_id, user_id,
};
use serde_json::{Value as JsonValue, json, to_vec};
use tokio::{
	sync::{Mutex, Notify, watch},
	time::{sleep, timeout},
};
use tuwunel_core::{Err, Result, config::Figment, err, implement, utils::BoolExt};
use tuwunel_database::{Engine, Map};
use tuwunel_matrix::pdu::{PduBuilder, PduCount, PduId, RawPduId};

use self::worker::WAIT;
use super::key::{
	Audience, Effect, Key, Lane, adoption_gate, appservice, appservice_state, audience, decode,
	encode, federation, gate, lane, park, tag, unpark,
};
use crate::{
	Services,
	globals::Service as Globals,
	test_utils::{
		append_built, fixture, member_event, pdu_id, pdu_json, public_room, released_after,
		signed, timeline_event, timeline_room,
	},
};

// The create event and the join rules a member event of an `opened` room cites.
type Cited = (OwnedEventId, OwnedEventId);

type Placed = (OwnedEventId, RawPduId);

/// Hooks the runs, the reads and the hints call, which a test sets to park,
/// fail, stop or follow the worker.
///
/// Each changes nothing until a test sets it; the counters only count. A run
/// calls its hooks before its locks, where its effect would run, and around its
/// commit. A read of a lane or of a rescan calls its hooks as it begins and for
/// each key it yields. A hint calls its hook as its guard sends it, and when the
/// channel is full, before the rescan flag is set.
#[derive(Default)]
pub(super) struct Hooks {
	/// A test holds this to pause runs before they lock their events.
	park: Mutex<()>,

	/// A run notifies the test as it reaches `park`.
	parked: Notify,

	/// A test holds this to pause runs under their locks, before their commits.
	commit: Mutex<()>,

	/// A run notifies the test immediately before waiting on `commit`.
	committing: Notify,

	/// Where a run exits the process, as a crash would stop it.
	exit: OnceLock<Exit>,

	/// The events of committed runs, in commit order.
	runs: watch::Sender<Vec<RawPduId>>,

	/// Hints sent before the counts gating their records retired.
	early: AtomicUsize,

	/// Hints sent for records not yet readable, which a runner they woke at
	/// once would find missing.
	unwritten: AtomicUsize,

	/// Set by a test to empty the channel as a hint finds it full.
	empty_when_full: AtomicBool,

	/// Runs still to fail where their effects would run, one taken by each.
	failing: AtomicUsize,

	/// Set by a test to fail the reads of lanes and rescans.
	unreadable: AtomicBool,

	/// Reads of lanes and rescans begun, failed or not.
	reads: watch::Sender<usize>,

	/// Keys the reads of lanes and rescans have yielded.
	visits: AtomicUsize,

	/// Given by a test as a tick of the worker.
	tick: Notify,

	/// Failed runs that parked their records or put off their retries.
	parks: watch::Sender<usize>,

	/// Sweeps of the parked records finished.
	sweeps: watch::Sender<usize>,
}

/// Where a run exits the process.
#[derive(Debug, Eq, PartialEq)]
enum Exit {
	/// Before the first run's commit.
	Before,

	/// Before the first run's commit, after flushing every earlier write to the
	/// WAL, as a corked producer's are when a crash follows the flush.
	Flushed,

	/// Between the first run's write and its flush.
	Written,

	/// Once this many runs have committed.
	After(usize),
}

const UNKNOWN: u8 = 0x7E;

/// A test watches an idle worker this long for reads it should not make.
const QUIET: Duration = Duration::from_millis(200);

/// A parked row holds its record's event, when it is next due in Unix
/// milliseconds, and how many of its runs have failed.
type ParkedRow = (RawPduId, u64, u32);

#[test]
fn key_bytes() {
	let normal = pdu_id(0x0102);
	let key = encode(&normal, tag::PROBE);
	let probe = Lane { shortroomid: 1, tag: tag::PROBE };

	assert_eq!(key.as_slice(), [0, 0, 0, 0, 0, 0, 0, 1, 0xFF, 0, 0, 0, 0, 0, 0, 1, 2]);
	assert_eq!(decode(&key), (probe, normal), "a normal key splits back");
	assert_eq!(lane(&key), probe);
	assert_eq!(&key[..9], probe.prefix(), "the lane's prefix leads its keys");
	assert_eq!(gate(&normal), 0x0102, "a normal record waits for its own count");

	let backfilled = backfilled(1, -3);
	let backfilled_key = encode(&backfilled, tag::PROBE);

	assert_eq!(backfilled_key.as_slice(), [
		0, 0, 0, 0, 0, 0, 0, 1, 0xFF, 0, 0, 0, 0, 0, 0, 0, 0, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
		0xFF, 0xFD
	]);

	assert_eq!(decode(&backfilled_key), (probe, backfilled), "a backfilled key splits back");
	assert!(backfilled_key < key, "a backfilled record sorts before every normal one");
	assert_eq!(gate(&backfilled), 3, "a backfilled record waits for its allocation");
}

#[test]
fn lane_order() {
	let adopt = Lane { shortroomid: 1, tag: tag::ADOPT_REPLIES };
	let last = Lane { shortroomid: 1, tag: 0xFF };

	assert_eq!(adopt.successor(), Some(Lane { shortroomid: 1, tag: 5 }.prefix()));
	assert_eq!(last.successor(), Some(Lane { shortroomid: 2, tag: 0 }.prefix()));
	assert_eq!(Lane { shortroomid: u64::MAX, tag: 0xFF }.successor(), None);
	assert_eq!(last.effect(), Some(Effect::Probe));
	assert_eq!(Lane { shortroomid: 1, tag: UNKNOWN }.effect(), None, "an unknown tag");
	assert_eq!(u8::from(Effect::Probe), tag::PROBE);
	assert_eq!(u8::from(Effect::Appservice), 3, "an appservice record's tag");
	assert_eq!(Effect::from_tag(3), Some(Effect::Appservice));
}

#[test]
fn purge_covers_every_known_effect() {
	let known = (0..=u8::MAX).filter_map(Effect::from_tag);

	assert!(
		known.eq(Effect::ALL.iter().copied()),
		"an effect this build runs is one a purge deletes"
	);
}

#[test]
fn value_bytes() {
	let redaction = 9_u64.to_be_bytes();
	let parked = park(0x0A0B, 3, &redaction);

	assert_eq!(adoption_gate(&redaction), 9);
	assert_eq!(parked.as_slice(), [
		0, 0, 0, 0, 0, 0, 0x0A, 0x0B, 0, 0, 0, 3, 0, 0, 0, 0, 0, 0, 0, 9
	]);

	assert_eq!(unpark(&parked), (0x0A0B, 3, redaction.as_slice()));
	assert_eq!(unpark(&park(1, 0, &[])), (1, 0, [].as_slice()));

	assert_eq!(u8::from(Audience::Room), 0);
	assert_eq!(u8::from(Audience::RoomAndTarget), 1);
	assert_eq!(audience(&[0]), (Audience::Room, None), "a federation value names its audience");
	assert_eq!(audience(&[1]), (Audience::RoomAndTarget, None));
	assert_eq!(unpark(&park(2, 1, &[1])), (2, 1, [1].as_slice()), "parked behind a head");

	assert_eq!(appservice_state(&[]), None, "an appservice value may name no state");
	assert_eq!(unpark(&park(3, 1, &[])), (3, 1, [].as_slice()), "an appservice value, parked");
}

#[test]
fn federation_values_name_their_room_state() {
	let version = 0x0102_0304_0506_0708;
	let named = federation(Audience::RoomAndTarget, Some(version));
	let unnamed = federation(Audience::Room, None);

	assert_eq!(named.as_slice(), [1, 1, 2, 3, 4, 5, 6, 7, 8], "the audience, then the state");
	assert_eq!(unnamed.as_slice(), [0], "the audience alone");
	assert_eq!(audience(&named), (Audience::RoomAndTarget, Some(version)), "read back");
	assert_eq!(audience(&unnamed), (Audience::Room, None));
	assert!(!park(1, 1, &named).spilled(), "parked inline");
}

#[test]
fn appservice_values_name_their_room_state() {
	let version = 0x0102_0304_0506_0708;
	let named = appservice(Some(version));
	let unnamed = appservice(None);

	assert_eq!(named.as_slice(), [1, 2, 3, 4, 5, 6, 7, 8], "the state alone");
	assert!(unnamed.is_empty(), "nothing without a state");
	assert_eq!(appservice_state(&named), Some(version), "read back");
	assert_eq!(appservice_state(&unnamed), None);
	assert!(!park(1, 1, &named).spilled(), "parked inline");
}

#[test]
#[should_panic(expected = "unrecognized RawId length")]
fn short_key_panics() {
	assert_eq!(decode(&[0; 16]).0, Lane::default(), "never decodes");
}

#[test]
#[should_panic(expected = "capacity exceeded")]
fn long_key_panics() {
	assert_eq!(decode(&[0; 26]).0, Lane::default(), "never decodes");
}

#[test]
#[should_panic(expected = "an obligation key carries its effect")]
fn tagless_key_panics() {
	assert_eq!(lane(&[0; 8]), Lane::default(), "never decodes");
}

#[test]
#[should_panic(expected = "a federation value names an audience")]
fn unknown_audience_panics() {
	assert_eq!(audience(&[2]), (Audience::Room, None), "never decodes");
}

#[test]
#[should_panic(expected = "a federation value is one byte, or nine")]
fn wide_audience_panics() {
	assert_eq!(audience(&[0, 0]), (Audience::Room, None), "never decodes");
}

#[test]
#[should_panic(expected = "an appservice value is empty, or eight bytes")]
fn narrow_appservice_value_panics() {
	assert_eq!(appservice_state(&[0; 3]), None, "never decodes");
}

#[test]
#[should_panic(expected = "an adopt-replies value is eight bytes")]
fn narrow_adoption_value_panics() {
	assert_eq!(adoption_gate(&[0; 7]), 0, "never decodes");
}

#[test]
#[should_panic(expected = "an adopt-replies value is eight bytes")]
fn wide_adoption_value_panics() {
	assert_eq!(adoption_gate(&[0; 9]), 0, "never decodes");
}

#[test]
#[should_panic(expected = "a parked value carries its attempts")]
fn short_parked_value_panics() {
	assert_eq!(unpark(&[0; 11]).0, 0, "never decodes");
}

#[tokio::test]
async fn lanes_seek_past_each_lane() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let outstanding = &services.db["roomeffectpdu_obligation"];
	let parked = &services.db["roomeffectpdu_parked"];

	for (id, tag) in [
		(normal(1, 7), tag::PROBE),
		(backfilled(1, -2), tag::PROBE),
		(normal(1, 5), tag::PROBE),
		(normal(1, 6), UNKNOWN),
		(normal(2, 3), tag::PROBE),
	] {
		outstanding.insert(&encode(&id, tag), b"");
	}

	parked.insert(&encode(&normal(4, 1), tag::PROBE), park(0, 1, &[]));

	let lanes: Vec<_> = services.obligations.lanes().try_collect().await?;

	assert_eq!(
		lanes,
		[Lane { shortroomid: 1, tag: tag::PROBE }, Lane {
			shortroomid: 2,
			tag: tag::PROBE
		},],
		"each runnable lane once, in key order; no unknown or parked one"
	);

	Ok(())
}

#[tokio::test]
async fn purge_takes_the_events_records() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let outstanding = &services.db["roomeffectpdu_obligation"];
	let parked = &services.db["roomeffectpdu_parked"];
	let room = room_id!("!purged:localhost");
	let purged = event_id!("$purged:localhost");
	let kept = event_id!("$kept:localhost");

	seed_event(services, room, purged, pdu_id(1))?;
	seed_event(services, room, kept, pdu_id(2))?;

	let records = [
		encode(&pdu_id(1), tag::PROBE),
		encode(&pdu_id(1), UNKNOWN),
		encode(&pdu_id(2), tag::PROBE),
	];

	for record in &records {
		outstanding.insert(record, b"");
		parked.insert(record, park(0, 1, &[]));
	}

	let lock = services.timeline.mutex_event.lock(purged).await;
	let meanwhile = async {
		assert!(present(outstanding, &records[0]).await, "the purge waits for the event");
	};

	let purge = services
		.timeline
		.purge_history(room, PduCount::Normal(2), true);

	let count = released_after(lock, meanwhile, purge).await?;

	assert_eq!(count, 1, "one event is purged");
	assert!(!services.timeline.pdu_exists(purged).await, "the event is gone");

	for map in [outstanding, parked] {
		assert!(!present(map, &records[0]).await, "the event's record goes with it");
		assert!(present(map, &records[1]).await, "an unknown tag waits for its room");
		assert!(present(map, &records[2]).await, "a later event's record stays");
	}

	Ok(())
}

#[tokio::test]
async fn purge_skips_a_row_taken_while_it_waited() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!raced:localhost");
	let event = event_id!("$raced:localhost");
	let placed_again = pdu_id(5);

	seed_event(services, room, event, pdu_id(1))?;

	let lock = services.timeline.mutex_event.lock(event).await;
	let meanwhile = async {
		services.db["pduid_pdu"].remove(&pdu_id(1));
		services.db["eventid_pduid"].insert(event, placed_again.as_bytes());
	};

	let purge = services
		.timeline
		.purge_history(room, PduCount::Normal(2), true);

	let count = released_after(lock, meanwhile, purge).await?;

	assert_eq!(count, 0, "a row another purge took is not counted again");
	assert_eq!(
		services.timeline.get_pdu_id(event).await?,
		placed_again,
		"the event's new placement keeps its mapping"
	);

	Ok(())
}

#[tokio::test]
async fn room_deletion_sweeps_records_first() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let outstanding = &services.db["roomeffectpdu_obligation"];
	let parked = &services.db["roomeffectpdu_parked"];
	let room = room_id!("!deleted:localhost");
	let event = event_id!("$held:localhost");
	let foreign = encode(&normal(2, 1), tag::PROBE);

	seed_event(services, room, event, pdu_id(1))?;

	let running = encode(&pdu_id(1), tag::PROBE);
	let gone = encode(&pdu_id(2), tag::PROBE);
	let unknown = encode(&pdu_id(1), UNKNOWN);
	let undecodable = [0, 0, 0, 0, 0, 0, 0, 1, UNKNOWN, 0, 0, 1];

	outstanding.insert(&running, b"");
	outstanding.insert(&unknown, b"");
	outstanding.insert(&undecodable, b"");
	outstanding.insert(&foreign, b"");
	parked.insert(&gone, park(0, 1, &[]));

	let lock = services.timeline.mutex_event.lock(event).await;
	let meanwhile = async {
		assert!(present(outstanding, &running).await, "the sweep waits for the runner");
		outstanding.remove(&running);
	};

	let sweep = services.obligations.delete_room(room);

	released_after(lock, meanwhile, sweep).await?;

	let swept: [&[u8]; 3] = [&running, &unknown, &undecodable];

	for record in swept {
		assert!(!present(outstanding, record).await, "the room's records are gone");
	}

	assert!(!present(parked, &gone).await, "a parked record goes, its event gone too");
	assert!(present(outstanding, &foreign).await, "another room's record stays");

	outstanding.insert(&running, b"");

	let state_lock = services.state.mutex.lock(room).await;
	let lock = services.timeline.mutex_event.lock(event).await;
	let meanwhile = async {
		let timeline = services.timeline.pdu_exists(event).await;

		assert!(timeline, "the sweep waits before the room's timeline goes");
	};

	let delete = services
		.delete
		.delete_room(room, false, state_lock);

	released_after(lock, meanwhile, delete).await?;

	assert!(!present(outstanding, &running).await, "deleting the room sweeps its records");
	assert!(present(outstanding, &foreign).await, "and only its own");

	Ok(())
}

/// Parks the run while a test holds the park.
///
/// It wakes `parked` before it waits, so a test holding the park learns that
/// the run has reached it.
#[implement(Hooks)]
pub(super) async fn park(&self) {
	self.parked.notify_one();
	drop(self.park.lock().await);
}

/// Exits the process when a test requests a pre-commit crash, flushing the
/// WAL first when it asked for that, or waits on the commit mutex while holding
/// the run's locks.
///
/// After restart, the runner can retry the uncommitted record. A parked run
/// has built its transition from the row it read, so a test can show what
/// waits for its locks.
#[implement(Hooks)]
pub(super) async fn before_commit(&self, engine: &Engine) {
	match self.exit.get() {
		| Some(Exit::Before) => exit(0),
		| Some(Exit::Flushed) => {
			engine.flush().expect("the WAL flushes");
			exit(0);
		},
		| _ => {},
	}

	self.committing.notify_one();
	drop(self.commit.lock().await);
}

/// Counts the hints a staging is about to send whose records' counts have
/// not retired.
///
/// Such a hint can reach the runner while the record still waits for its
/// count, and nothing would hint it again, so a test expects none.
#[implement(Hooks)]
pub(super) fn hinting(&self, globals: &Globals, records: &Map, hints: &[Key]) {
	let early = hints
		.iter()
		.filter(|key| !globals.count_retired(hinted_gate(records, key)))
		.count();

	let unwritten = hints
		.iter()
		.filter(|key| records.exists_blocking(key.as_slice()).is_err())
		.count();

	self.early.fetch_add(early, Ordering::Relaxed);
	self.unwritten
		.fetch_add(unwritten, Ordering::Relaxed);
}

/// Returns the count a hinted record waits for.
///
/// An adoption record's count is the one stored in its value, and any other
/// record's is its event's own. An adoption record not yet readable waits for
/// nothing here; the hook counts it as unwritten instead.
fn hinted_gate(records: &Map, key: &[u8]) -> u64 {
	let (lane, pdu_id) = decode(key);

	match lane.effect() {
		| Some(Effect::AdoptReplies) => records
			.get_blocking(key)
			.map_or(0, |value| adoption_gate(&value)),
		| _ => gate(&pdu_id),
	}
}

/// Counts the hints sent so far for records not yet readable.
///
/// Read only with no worker running: a run between a record's commit and its
/// hint deletes the record, and the hint then counts here too.
#[implement(super::Service)]
#[inline]
pub(crate) fn unwritten_hints(&self) -> usize { self.hooks.unwritten.load(Ordering::Relaxed) }

/// Empties the channel a hint found full, before the rescan flag is set, when a
/// test asked for it.
///
/// A worker taking every waiting hint just then reads the flag before it is
/// set, so only the hint's second offer wakes it again.
#[implement(Hooks)]
pub(super) fn overflowed(&self, receiver: &Receiver<Key>) {
	if self.empty_when_full.load(Ordering::Relaxed) {
		receiver.drain().for_each(drop);
	}
}

/// Fails a run where its effect would run, when a test asked for failures,
/// taking one.
///
/// The worker's runs share its one task, and a test arming it for a producer's
/// inline run starts no worker until that run has taken its failure, so the
/// check and the take never race.
#[implement(Hooks)]
pub(super) fn fail(&self) -> Result {
	if self.failing.load(Ordering::Relaxed) == 0 {
		return Ok(());
	}

	self.failing.fetch_sub(1, Ordering::Relaxed);

	Err!("the test failed the run")
}

/// Waits for a test to give the worker a tick.
///
/// A tick given before the worker waits is kept, so the worker takes it as soon
/// as it next waits.
#[implement(Hooks)]
pub(super) async fn given_tick(&self) { self.tick.notified().await; }

/// Counts a read of a lane or a rescan, failing it when a test asked for it.
///
/// A failed read is counted too, so a test sees every read the worker begins.
#[implement(Hooks)]
pub(super) fn read(&self) -> Result {
	self.reads
		.send_modify(|reads| *reads = reads.saturating_add(1));

	BoolExt::ok_or_else(self.unreadable.load(Ordering::Relaxed).is_false(), || {
		err!(Database("the test failed the read"))
	})
}

#[implement(Hooks)]
pub(super) fn visit(&self) { self.visits.fetch_add(1, Ordering::Relaxed); }

#[implement(Hooks)]
pub(super) fn parked_record(&self) {
	self.parks
		.send_modify(|parks| *parks = parks.saturating_add(1));
}

#[implement(Hooks)]
pub(super) fn swept(&self) {
	self.sweeps
		.send_modify(|sweeps| *sweeps = sweeps.saturating_add(1));
}

/// Exits the process when a test requests a crash between a run's write and
/// its flush.
///
/// What survives is only what an earlier flush made durable, so a test can show
/// what the run flushed before its write.
#[implement(Hooks)]
pub(super) fn written(&self) {
	if self.exit.get() == Some(&Exit::Written) {
		exit(0);
	}
}

/// Records a committed run, then exits when a test asked for it.
///
/// Exiting there, after the flush and before anything else, shows whether the
/// commit alone survives a crash.
#[implement(Hooks)]
pub(super) fn committed(&self, pdu_id: RawPduId) {
	self.runs.send_modify(|runs| runs.push(pdu_id));

	if self.exit.get() == Some(&Exit::After(self.runs.borrow().len())) {
		exit(0);
	}
}

fn backfilled(shortroomid: u64, count: i64) -> RawPduId {
	PduId {
		shortroomid,
		count: PduCount::Backfilled(count),
	}
	.into()
}

fn normal(shortroomid: u64, count: u64) -> RawPduId {
	PduId {
		shortroomid,
		count: PduCount::Normal(count),
	}
	.into()
}

/// Stores an accepted message at `id`, mapping `room` to the short id `id`
/// leads with.
fn seed_event(services: &Services, room: &RoomId, event: &EventId, id: RawPduId) -> Result {
	let sender = user_id!("@sender:localhost");
	let content = json!({"msgtype": "m.text", "body": "obligated"});
	let pdu = pdu_json(event, room, sender, "m.room.message", &content);

	store_pdu(services, room, event, id, &pdu)
}

/// Stores `pdu` as the accepted event `event` at `id`, mapping `room` to the
/// short id `id` leads with.
///
/// A run resolves its record's event through these rows, and a purge finds the
/// room's history through the mapping.
fn store_pdu(
	services: &Services,
	room: &RoomId,
	event: &EventId,
	id: RawPduId,
	pdu: &JsonValue,
) -> Result {
	services.db["roomid_shortroomid"].insert(room, id.shortroomid());
	services.db["pduid_pdu"].insert(&id, to_vec(pdu)?);
	services.db["eventid_pduid"].insert(event, id.as_bytes());

	Ok(())
}

/// Lays down the first three events of `@bob:localhost`'s public v11 room.
///
/// They are events of the room's timeline, so its membership index and its state
/// agree. What a later member event cites is returned.
#[tracing::instrument(level = "debug", skip_all)]
async fn opened(services: &Services, room: &RoomId) -> Result<Cited> {
	let events = public_room(services, room)?;
	let [(create, _), _, (rules, _)] = events.clone();

	timeline_room(services, room, events).await?;

	Ok((create, rules))
}

/// Appends a member event of `user`'s own to an [`opened`] room.
///
/// The event's ID is returned with its position in the timeline.
#[tracing::instrument(level = "debug", skip_all)]
async fn member(
	services: &Services,
	room: &RoomId,
	(create, rules): &Cited,
	user: &UserId,
	membership: &str,
) -> Result<Placed> {
	let event = member_event(room, user, membership, create, rules);
	let event = signed(services, &RoomVersionId::V11, event)?;
	let event_id = event.0.clone();
	let id = timeline_event(services, room, event).await?;

	Ok((event_id, id))
}

/// Builds and appends an event of `@bob:localhost`'s, returning its position.
///
/// The records its write staged are outstanding there, as no worker runs.
#[tracing::instrument(level = "debug", skip_all)]
async fn built(services: &Services, room: &RoomId, builder: PduBuilder) -> Result<RawPduId> {
	let event_id = append_built(services, room, builder).await?;

	services.timeline.get_pdu_id(&event_id).await
}

/// Asserts that the record at `key` is parked, keeping `value` behind its head.
///
/// One that is absent or cannot be read fails as one holding another value does.
#[tracing::instrument(level = "debug", skip_all)]
async fn assert_keeps(services: &Services, key: &Key, value: &[u8]) {
	let parked = services.db["roomeffectpdu_parked"]
		.get(key)
		.await
		.ok();

	let kept = parked.as_deref().map(|parked| unpark(parked).2);

	assert_eq!(kept, Some(value), "its record parked, keeping its value");
}

async fn present(map: &Arc<Map>, key: &[u8]) -> bool { map.exists(key).await.is_ok() }

/// Counts hints sent before their records' counts retired.
///
/// Such a hint can reach the runner while its record still waits on the
/// count, and nothing hints the record again until a restart.
fn early(services: &Services) -> usize {
	services
		.obligations
		.hooks
		.early
		.load(Ordering::Relaxed)
}

/// Gives the worker a tick, then waits for the sweep it starts.
///
/// The sweep's retries have finished when it returns, so the caller can read
/// their results; a rescan the tick started may still be running.
async fn tick(services: &Services) {
	let hooks = &services.obligations.hooks;
	let sweeps = hooks.sweeps.borrow().saturating_add(1);

	hooks.tick.notify_one();
	reached(&hooks.sweeps, sweeps).await;
}

/// Waits for a hook's count to reach `count`.
///
/// # Panics
///
/// When it does not within [`WAIT`].
async fn reached(counter: &watch::Sender<usize>, count: usize) {
	let mut counter = counter.subscribe();
	let reached = counter.wait_for(|&reached| reached >= count);

	timeout(WAIT, reached)
		.await
		.expect("the count is reached in time")
		.expect("the hooks outlive the wait");
}

/// Waits for a hook's count to stay still while the worker idles, returning it.
///
/// The count must hold for one whole [`QUIET`] wait, so reads still under way
/// as the call begins are counted before it returns.
///
/// # Panics
///
/// When it still moves after [`WAIT`], as a worker re-reading a failing cursor
/// would.
async fn idle(counter: &watch::Sender<usize>) -> usize {
	timeout(WAIT, settled(counter))
		.await
		.expect("the worker goes idle in time")
}

/// Waits for a hook's count to hold for one whole [`QUIET`] wait, returning it.
async fn settled(counter: &watch::Sender<usize>) -> usize {
	let count = *counter.borrow();

	sleep(QUIET).await;

	if *counter.borrow() == count {
		return count;
	}

	Box::pin(settled(counter)).await // recursion cycle
}

async fn parked(services: &Services) -> Result<Vec<ParkedRow>> {
	services.db["roomeffectpdu_parked"]
		.raw_stream()
		.map_ok(|(key, parked)| {
			let (due, attempts, _) = unpark(parked);

			(decode(key).1, due, attempts)
		})
		.try_collect()
		.await
}

fn room_at(shortroomid: u64) -> OwnedRoomId {
	RoomId::parse(format!("!r{shortroomid}:localhost")).expect("a valid room id")
}
