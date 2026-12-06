//! A membership transition commits its rows and any predecessor account data
//! in one write.
//!
//! Watchers check the other rows when one of the write's rows first becomes
//! readable, and lock tests park a transition behind the user's account data
//! lock while a client write lands.

use std::{
	borrow::Cow,
	fmt::Debug,
	pin::pin,
	sync::{Arc, OnceLock},
	task::{Wake, Waker},
	time::Duration,
};

use futures::{StreamExt, future::join};
use ruma::{
	EventId, RoomId, UserId, event_id,
	events::{
		GlobalAccountDataEventType, RoomAccountDataEventType, StateEventType,
		push_rules::PushRulesEvent, room::member::MembershipState,
	},
	push::{AnyPushRuleRef, RuleKind},
	room_id, server_name, user_id,
};
use serde::Serialize;
use serde_json::{Value as JsonValue, json};
use tokio::time::timeout;
use tuwunel_core::{Result, config::Figment, itertools::Itertools, utils::u64_from_bytes};
use tuwunel_database::{keyval::KeyBuf, serialize_key};

use super::super::{FORGOTTEN_STATE, MembershipUpdate};
use crate::{
	Services,
	account_data::{Revision, Updating},
	test_utils::{
		disabled_room_rules, fixture, membership_update, pdu_json, poll_once,
		put_disabled_room_rules, save_room_state, set_membership, store_outlier, with_state_key,
	},
};

/// A test holding the user's lock lets an update run this long, then counts it
/// as waiting for the lock.
///
/// Timing out the pinned borrow leaves the update alive, so it resumes from its
/// place in the lock's queue once the test releases the lock.
const PARKED: Duration = Duration::from_millis(500);

const BOB: &str = "@bob:localhost";

/// A row a probe watches: its map's name and its key.
type WatchedRow = (&'static str, KeyBuf);

/// What each probe saw, by row: `None` when its row never notified.
type Observations = Vec<Option<bool>>;

/// Records the predicate's result when the watched row first wakes the probe.
///
/// The predicate runs while the notifying write is the newest, so a row a
/// later write adds is not readable to it.
struct Probe<Predicate> {
	services: Arc<Services>,
	predicate: Predicate,
	readable: OnceLock<bool>,
}

impl<Predicate> Wake for Probe<Predicate>
where
	Predicate: Fn(&Services) -> bool + Send + Sync + 'static,
{
	fn wake(self: Arc<Self>) { self.wake_by_ref(); }

	fn wake_by_ref(self: &Arc<Self>) {
		let readable = (self.predicate)(&self.services);

		self.readable.set(readable).ok();
	}
}

/// A first join into a successor room commits its membership rows, the room's
/// counts, the once-joined marker and its three copies in one write.
///
/// Each watched row, the join's and each copy's blob and pointer, has its own
/// probe, which checks at its first notification that every expected row is
/// already readable, so a row committed in a write of its own, before or after
/// the others, fails a probe. The copies are keyed by the
/// join's count, each pointer names its blob, and they carry the predecessor's
/// tags, list the room beside its predecessor in `m.direct`, and copy the room
/// push rule with its enabled state.
#[tokio::test]
async fn a_join_commits_its_rows_and_copies_in_one_write() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	successor(services, new(), event_id!("$new-create"), old()).await?;
	predecessor_data(services, alice()).await?;

	let count = services.globals.next_count();
	let join_count = *count;
	let rows = join_rows(join_count)?;
	let join = copying_join(new(), alice(), join_count);
	let seen = one_write(services, join, &rows, move |services| {
		join_rows_readable(services, join_count)
	})
	.await?;

	drop(count);

	assert!(seen.iter().all(|seen| *seen == Some(true)), "a row outside the write: {seen:?}");

	let tags: JsonValue = services
		.account_data
		.get_room(new(), alice(), RoomAccountDataEventType::Tag)
		.await?;

	assert_eq!(tags["content"], json!({ "tags": { "u.work": {} } }), "the tags copied");
	assert_eq!(direct(services, alice()).await?[BOB], json!([old(), new()]), "listed beside it");

	let rules: PushRulesEvent = services
		.account_data
		.get_global(alice(), GlobalAccountDataEventType::PushRules)
		.await?;

	let rule = rules.content.global.get(RuleKind::Room, new());

	assert!(
		matches!(rule, Some(AnyPushRuleRef::Room(rule)) if !rule.enabled),
		"the rule copied with its enabled state"
	);

	Ok(())
}

/// Makes `room_id`'s current state a lone create event naming `predecessor`.
///
/// No member event is stored, so a test's transitions are the room's only
/// membership.
async fn successor(
	services: &Services,
	room_id: &RoomId,
	event_id: &EventId,
	predecessor: &RoomId,
) -> Result {
	let content = json!({
		"room_version": "11",
		"predecessor": { "room_id": predecessor, "event_id": "$tombstone" },
	});

	let pdu = pdu_json(event_id, room_id, user_id!("@bob:localhost"), "m.room.create", &content);
	let pdu = with_state_key(pdu, "");
	let create = StateEventType::RoomCreate;
	let entry = store_outlier(services, &create, "", event_id, pdu).await?;

	save_room_state(services, room_id, Arc::new([entry].into())).await?;

	Ok(())
}

fn new() -> &'static RoomId { room_id!("!new:localhost") }

fn old() -> &'static RoomId { room_id!("!old:localhost") }

/// Gives `user_id` tags in [`old`], an `m.direct` listing naming it and a
/// disabled room push rule for it.
///
/// The rule is disabled so a copy shows whether its enabled state travelled.
async fn predecessor_data(services: &Services, user_id: &UserId) -> Result {
	services
		.account_data
		.update(Some(old()), user_id, RoomAccountDataEventType::Tag, &tags_event("u.work"))
		.await?;

	put_direct(services, user_id, &json!({ BOB: [old()] })).await?;
	put_disabled_room_rules(services, user_id, [old()]).await
}

fn alice() -> &'static UserId { user_id!("@alice:localhost") }

fn tags_event(tag: &str) -> JsonValue {
	json!({ "type": "m.tag", "content": { "tags": { tag: {} } } })
}

async fn put_direct(services: &Services, user_id: &UserId, content: &JsonValue) -> Result {
	let event = json!({ "type": "m.direct", "content": content });

	services
		.account_data
		.update(None, user_id, event_type(&GlobalAccountDataEventType::Direct), &event)
		.await
}

fn event_type(kind: &GlobalAccountDataEventType) -> RoomAccountDataEventType {
	kind.to_string().into()
}

fn probe<Predicate>(services: &Arc<Services>, predicate: Predicate) -> Arc<Probe<Predicate>>
where
	Predicate: Fn(&Services) -> bool + Send + Sync + 'static,
{
	Arc::new(Probe {
		services: services.clone(),
		predicate,
		readable: OnceLock::new(),
	})
}

/// Checks whether a first join into [`new`] made its membership rows, counts,
/// server row, once-joined marker and three copy blobs readable.
///
/// The copy blobs are looked up under the join's count, so a blob found is the
/// join's own copy, not an older revision.
fn join_rows_readable(services: &Services, count: u64) -> bool {
	let copy = |room: Option<&'static RoomId>, kind: &'static str| {
		let blob = (room, alice(), count, kind);

		readable(services, "roomuserdataid_accountdata", blob)
			&& names(services, (room, alice(), kind), blob)
	};

	readable(services, "userroomid_joined", (alice(), new()))
		&& readable(services, "roomuserid_joined", (new(), alice()))
		&& aggregate_count(services, "roomid_joinedcount", new()) == Some(1)
		&& readable(services, "roomserverids", (new(), "localhost"))
		&& readable(services, "roomuseroncejoinedids", (alice(), new()))
		&& copy(Some(new()), "m.tag")
		&& copy(None, "m.direct")
		&& copy(None, "m.push_rules")
}

/// Lists the rows a first join into [`new`] writes for probes to watch: the
/// join row, and each copy's blob, keyed by the join's count, and pointer.
fn join_rows(count: u64) -> Result<Vec<WatchedRow>> {
	let blob = |room: Option<&RoomId>, kind: &str| serialize_key((room, alice(), count, kind));
	let pointer = |room: Option<&RoomId>, kind: &str| serialize_key((room, alice(), kind));
	let rows = vec![
		("roomuserid_joined", serialize_key((new(), alice()))?),
		("roomuserdataid_accountdata", blob(Some(new()), "m.tag")?),
		("roomuserdataid_accountdata", blob(None, "m.direct")?),
		("roomuserdataid_accountdata", blob(None, "m.push_rules")?),
		("roomusertype_roomuserdataid", pointer(Some(new()), "m.tag")?),
		("roomusertype_roomuserdataid", pointer(None, "m.direct")?),
		("roomusertype_roomuserdataid", pointer(None, "m.push_rules")?),
	];

	Ok(rows)
}

/// Checks whether the account-data pointer names the supplied blob key.
fn names<Pointer, Blob>(services: &Services, pointer: Pointer, blob: Blob) -> bool
where
	Pointer: Serialize + Debug,
	Blob: Serialize + Debug,
{
	let (Ok(pointer), Ok(blob)) = (serialize_key(pointer), serialize_key(blob)) else {
		return false;
	};

	services.db["roomusertype_roomuserdataid"]
		.get_blocking(&pointer)
		.is_ok_and(|named| *named == *blob)
}

fn readable<Key>(services: &Services, map: &str, key: Key) -> bool
where
	Key: Serialize + Debug,
{
	serialize_key(key).is_ok_and(|key| services.db[map].get_blocking(&key).is_ok())
}

fn copying_join<'a>(
	room_id: &'a RoomId,
	user_id: &'a UserId,
	count: u64,
) -> MembershipUpdate<'a> {
	MembershipUpdate {
		copy_push_rule: true,
		..membership_update(room_id, user_id, MembershipState::Join, count)
	}
}

#[tracing::instrument(level = "debug", skip_all)]
async fn direct(services: &Services, user_id: &UserId) -> Result<JsonValue> {
	let event: JsonValue = services
		.account_data
		.get_global(user_id, GlobalAccountDataEventType::Direct)
		.await?;

	Ok(event["content"].clone())
}

/// Two first joins into successors of the user's direct rooms, waiting on the
/// user's account data lock, both land in `m.direct`.
///
/// Each reads the listing only once it holds the lock, so whichever takes it
/// second merges over the other's revision.
#[tokio::test]
async fn concurrent_successor_joins_both_list_in_m_direct() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (old_two, new_two) = (room_id!("!old-two:localhost"), room_id!("!new-two:localhost"));

	successor(services, new(), event_id!("$new-create"), old()).await?;
	successor(services, new_two, event_id!("$new-two-create"), old_two).await?;
	put_direct(services, alice(), &json!({ BOB: [old(), old_two] })).await?;

	let (one, two) = (services.globals.next_count(), services.globals.next_count());
	let updating = services.account_data.lock(alice()).await;
	let state_cache = &services.state_cache;
	let first = state_cache.update_membership(copying_join(new(), alice(), *one));
	let second = state_cache.update_membership(copying_join(new_two, alice(), *two));
	let (mut first, mut second) = (pin!(first), pin!(second));

	let (first_waited, second_waited) =
		join(timeout(PARKED, first.as_mut()), timeout(PARKED, second.as_mut())).await;

	assert!(
		first_waited.is_err() && second_waited.is_err(),
		"a join copied while its user's lock was held"
	);

	drop(updating);

	let (first, second) = join(first, second).await;

	first?;
	second?;
	drop((one, two));

	let listing = direct(services, alice()).await?;
	let listed: Vec<_> = listing[BOB]
		.as_array()
		.into_iter()
		.flatten()
		.filter_map(JsonValue::as_str)
		.sorted_unstable()
		.collect();

	let expected: Vec<_> = [old(), old_two, new(), new_two]
		.into_iter()
		.map(RoomId::as_str)
		.sorted_unstable()
		.collect();

	assert_eq!(listed, expected, "a successor missing from m.direct");

	Ok(())
}

/// A client's `m.direct` write landing between two successor joins, while the
/// second waits for the lock, is merged over, not lost.
///
/// The first join lists its room; the client writes a listing built on it; the
/// second join, the client's sequential successor, adds its room to that. One
/// `m.direct` revision remains, the one the pointer names.
#[tokio::test]
async fn a_join_parked_behind_a_client_write_merges_over_it() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let carol = "@carol:localhost";
	let new_two = room_id!("!new-two:localhost");

	successor(services, new(), event_id!("$new-create"), old()).await?;
	successor(services, new_two, event_id!("$new-two-create"), old()).await?;
	put_direct(services, alice(), &json!({ BOB: [old()] })).await?;
	join_copying(services, new_two, alice()).await?;

	let count = services.globals.next_count();
	let updating = services.account_data.lock(alice()).await;
	let joined = services
		.state_cache
		.update_membership(copying_join(new(), alice(), *count));

	let mut joined = pin!(joined);

	assert!(timeout(PARKED, joined.as_mut()).await.is_err(), "the join waits for the lock");

	let listing = json!({ BOB: [old(), new_two], carol: ["!dm:localhost"] });
	let client = json!({ "type": "m.direct", "content": listing });

	write_holding(services, updating, &GlobalAccountDataEventType::Direct, &client).await?;
	joined.await?;
	drop(count);

	let listed = direct(services, alice()).await?;

	assert_eq!(listed[BOB], json!([old(), new_two, new()]), "the join's room added");
	assert_eq!(listed[carol], json!(["!dm:localhost"]), "the client's write kept");

	let revisions = services
		.account_data
		.changes_since(None, alice(), 0, None)
		.count()
		.await;

	assert_eq!(revisions, 1, "a superseded m.direct revision is left beside the pointer's");

	Ok(())
}

/// Commits a client's global account data write as the holder of the user's
/// lock, then releases the lock.
///
/// The test's own guard is passed in: taking the lock again would leave the
/// write queued behind that guard.
async fn write_holding(
	services: &Services,
	updating: Updating,
	kind: &GlobalAccountDataEventType,
	event: &JsonValue,
) -> Result {
	let revision = Revision::new(None, alice(), event_type(kind), Cow::Borrowed(event))?;
	let count = services.globals.next_count();

	services
		.account_data
		.stage(services.db.txn(), &updating, revision, *count)
		.await
		.execute();

	drop(count);
	drop(updating);

	Ok(())
}

/// A client's full `m.direct` replacement after the join is exactly what the
/// user holds.
///
/// The join's listing of its room is part of the revision the replacement
/// supersedes, so any of it surviving fails the comparison.
#[tokio::test]
async fn a_client_replacement_after_the_join_wins() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let replacement = json!({ "@dave:localhost": ["!dave:localhost"] });

	successor(services, new(), event_id!("$new-create"), old()).await?;
	put_direct(services, alice(), &json!({ BOB: [old()] })).await?;
	join_copying(services, new(), alice()).await?;
	put_direct(services, alice(), &replacement).await?;

	assert_eq!(direct(services, alice()).await?, replacement);

	Ok(())
}

/// Records a local user's join flagged to copy its push rule.
///
/// The count is held until the join lands, so it cannot retire before the rows
/// it orders are written.
async fn join_copying(services: &Services, room_id: &RoomId, user_id: &UserId) -> Result {
	let count = services.globals.next_count();

	services
		.state_cache
		.update_membership(copying_join(room_id, user_id, *count))
		.await?;

	drop(count);

	Ok(())
}

/// A client's push-rule write landing while a join waits for the lock keeps
/// its rule beside the copied one.
///
/// The copy reads the ruleset only once it holds the lock, so it builds on the
/// client's revision.
#[tokio::test]
async fn a_push_rule_copy_parked_behind_a_rules_write_keeps_it() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let client_room = room_id!("!muted:localhost");

	successor(services, new(), event_id!("$new-create"), old()).await?;
	put_disabled_room_rules(services, alice(), [old()]).await?;

	let count = services.globals.next_count();
	let updating = services.account_data.lock(alice()).await;
	let joined = services
		.state_cache
		.update_membership(copying_join(new(), alice(), *count));

	let mut joined = pin!(joined);

	assert!(timeout(PARKED, joined.as_mut()).await.is_err(), "the join waits for the lock");

	let client = disabled_room_rules([old(), client_room]);

	write_holding(services, updating, &GlobalAccountDataEventType::PushRules, &client).await?;
	joined.await?;
	drop(count);

	assert!(has_rule(services, alice(), new()).await?, "the rule copied");
	assert!(has_rule(services, alice(), client_room).await?, "the client's rule kept");

	Ok(())
}

async fn has_rule(services: &Services, user_id: &UserId, room_id: &RoomId) -> Result<bool> {
	let rules: PushRulesEvent = services
		.account_data
		.get_global(user_id, GlobalAccountDataEventType::PushRules)
		.await?;

	let present = rules
		.content
		.global
		.get(RuleKind::Room, room_id)
		.is_some();

	Ok(present)
}

/// Only a join flagged to copy it copies the push rule, and a rejoin copies it
/// again while the tags stay as the first join left them.
///
/// Replayed and profile-change joins carry no flag; the predecessor's tags and
/// `m.direct` listing copy once, on the user's first join.
#[tokio::test]
async fn only_a_flagged_join_copies_the_push_rule_and_a_rejoin_copies_it_again() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let account_data = &services.account_data;

	successor(services, new(), event_id!("$new-create"), old()).await?;
	predecessor_data(services, alice()).await?;
	set_membership(services, new(), alice(), MembershipState::Join).await?;

	assert!(!has_rule(services, alice(), new()).await?, "an unflagged join copied the rule");

	set_membership(services, new(), alice(), MembershipState::Leave).await?;
	put_disabled_room_rules(services, alice(), [old()]).await?;
	account_data
		.update(Some(old()), alice(), RoomAccountDataEventType::Tag, &tags_event("u.later"))
		.await?;

	join_copying(services, new(), alice()).await?;

	assert!(has_rule(services, alice(), new()).await?, "the rejoin copied the rule");

	let tags: JsonValue = account_data
		.get_room(new(), alice(), RoomAccountDataEventType::Tag)
		.await?;

	assert_eq!(tags["content"], json!({ "tags": { "u.work": {} } }), "the tags copied again");

	Ok(())
}

/// A forced forget writes the departure tombstone in the same write as the
/// leave.
///
/// The departure's position stays for incremental sync; a forget that deleted
/// the row instead would drop it.
#[tokio::test]
async fn a_forced_forget_tombstones_the_departure_it_commits_with() -> Result {
	let config = Figment::new().merge(("rooms.forget_forced_upon_leave", true));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!forced:localhost");

	set_membership(services, room, alice(), MembershipState::Join).await?;
	set_membership(services, room, alice(), MembershipState::Leave).await?;

	let state =
		services.db["userroomid_leftstate"].get_blocking(&serialize_key((alice(), room))?)?;

	assert_eq!(&*state, FORGOTTEN_STATE, "the departure tombstoned");

	let departed = services
		.state_cache
		.get_departure_count(room, alice())
		.await?;

	assert_ne!(departed, 0, "the departure's position kept");

	Ok(())
}

/// An invite, a knock and a forced-forget leave each commit their rows and the
/// room's count in one write.
///
/// A probe watches every row each transition writes and checks all of them at
/// that row's first notification, so a row committed in a write of its own,
/// before or after the others, fails the probe on it or on them.
#[tokio::test]
async fn an_invite_a_knock_and_a_leave_each_commit_in_one_write() -> Result {
	let config = Figment::new().merge(("rooms.forget_forced_upon_leave", true));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!transitions:localhost");
	let (bob, carol) = (user_id!("@bob:localhost"), user_id!("@carol:localhost"));
	let via = server_name!("remote.example");
	let by_room = |map| (map, KeyBuf::from_slice(room.as_bytes()));

	set_membership(services, room, alice(), MembershipState::Join).await?;

	let invited = [
		("roomuserid_invitecount", serialize_key((room, bob))?),
		("userroomid_invitestate", serialize_key((bob, room))?),
		by_room("roomid_invitedcount"),
		by_room("roomid_inviteviaservers"),
	];

	let count = services.globals.next_count();
	let invite = MembershipUpdate {
		invite_via: Some(vec![via.to_owned()]),
		..membership_update(room, bob, MembershipState::Invite, *count)
	};

	let seen = one_write(services, invite, &invited, move |services| {
		let via_matches = services.db["roomid_inviteviaservers"]
			.get_blocking(room.as_bytes())
			.is_ok_and(|servers| *servers == *via.as_bytes());

		readable(services, "roomuserid_invitecount", (room, bob))
			&& readable(services, "userroomid_invitestate", (bob, room))
			&& aggregate_count(services, "roomid_invitedcount", room) == Some(1)
			&& via_matches
	})
	.await?;

	drop(count);

	assert_eq!(seen, [Some(true); 4], "the invite's rows and routing hints in one write");

	let knocked = [
		("roomuserid_knockedcount", serialize_key((room, carol))?),
		("userroomid_knockedstate", serialize_key((carol, room))?),
		by_room("roomid_knockedcount"),
	];

	let count = services.globals.next_count();
	let knock = membership_update(room, carol, MembershipState::Knock, *count);
	let seen = one_write(services, knock, &knocked, move |services| {
		readable(services, "roomuserid_knockedcount", (room, carol))
			&& readable(services, "userroomid_knockedstate", (carol, room))
			&& aggregate_count(services, "roomid_knockedcount", room) == Some(1)
	})
	.await?;

	drop(count);

	assert_eq!(seen, [Some(true); 3], "the knock's rows in one write");

	let left = [
		("roomuserid_leftcount", serialize_key((room, alice()))?),
		("userroomid_leftstate", serialize_key((alice(), room))?),
		by_room("roomid_joinedcount"),
	];

	let count = services.globals.next_count();
	let leave = membership_update(room, alice(), MembershipState::Leave, *count);
	let seen = one_write(services, leave, &left, move |services| {
		readable(services, "roomuserid_leftcount", (room, alice()))
			&& forgotten(services, alice(), room)
			&& !readable(services, "userroomid_joined", (alice(), room))
			&& aggregate_count(services, "roomid_joinedcount", room) == Some(0)
			&& !readable(services, "roomserverids", (room, "localhost"))
			&& !readable(services, "serverroomids", ("localhost", room))
	})
	.await?;

	drop(count);

	assert_eq!(seen, [Some(true); 3], "the leave's rows, tombstone and servers in one write");

	Ok(())
}

/// Applies a membership update while a probe watches each of `rows`, and
/// returns what each probe saw.
///
/// Every probe runs `predicate` at its row's first notification and records
/// the result. `None` means the row never notified. The caller holds the
/// update's count until this returns.
async fn one_write<Predicate>(
	services: &Arc<Services>,
	update: MembershipUpdate<'_>,
	rows: &[WatchedRow],
	predicate: Predicate,
) -> Result<Observations>
where
	Predicate: Fn(&Services) -> bool + Clone + Send + Sync + 'static,
{
	let probes: Vec<_> = rows
		.iter()
		.map(|_| probe(services, predicate.clone()))
		.collect();

	let watchers: Vec<_> = rows
		.iter()
		.zip(&probes)
		.map(|((map, key), probe)| {
			// Unpin for poll_once
			let mut watcher = Box::pin(services.db[*map].watch_raw_prefix_once(key));

			assert!(poll_once(watcher.as_mut(), &Waker::from(probe.clone())).is_pending());

			watcher
		})
		.collect();

	services
		.state_cache
		.update_membership(update)
		.await?;

	drop(watchers);

	let seen = probes
		.iter()
		.map(|probe| probe.readable.get().copied())
		.collect();

	Ok(seen)
}

fn forgotten(services: &Services, user_id: &UserId, room_id: &RoomId) -> bool {
	serialize_key((user_id, room_id))
		.ok()
		.and_then(|key| {
			services.db["userroomid_leftstate"]
				.get_blocking(&key)
				.ok()
		})
		.is_some_and(|state| state.as_ref().eq(FORGOTTEN_STATE))
}

fn aggregate_count(services: &Services, map: &str, room_id: &RoomId) -> Option<u64> {
	services.db[map]
		.get_blocking(room_id.as_bytes())
		.ok()
		.and_then(|count| u64_from_bytes(&count).ok())
}

/// The room's member counts and server set reflect a membership transition in
/// the same write.
///
/// They are read through the transition's write, so a room's first join counts
/// itself and records its server.
#[tokio::test]
async fn the_aggregate_counts_the_transition_it_commits_with() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!counted:localhost");
	let remote = user_id!("@remote:remote.example");
	let cache = &services.state_cache;
	let server = services.globals.server_name();

	set_membership(services, room, alice(), MembershipState::Join).await?;

	assert_eq!(cache.room_joined_count(room).await?, 1, "the first join counted itself");
	assert!(cache.server_in_room(server, room).await);

	set_membership(services, room, remote, MembershipState::Invite).await?;

	assert_eq!(cache.room_invited_count(room).await?, 1, "the invite counted itself");

	set_membership(services, room, alice(), MembershipState::Leave).await?;

	assert_eq!(cache.room_joined_count(room).await?, 0, "the leave uncounted the join");
	assert!(!cache.server_in_room(server, room).await);

	Ok(())
}
