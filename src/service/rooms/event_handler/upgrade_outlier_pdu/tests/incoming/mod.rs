//! An accepted federated event's state commits in the event's own write.
//!
//! In the branch most of these tests build, the room's invite-only rules first
//! soft-fail a remote join. When the branch's public join rules win resolution,
//! the write accepting the rules change replays the join.

mod crash;
mod departure;
mod extends;
mod memo;
mod pending;
mod protected;
mod recorded;
mod recount;
mod refund;
mod replaced;
mod waiting;

use futures::TryFutureExt;
use ruma::{
	EventId, OwnedEventId, RoomId, RoomVersionId, UserId, event_id, events::StateEventType,
	room_id, signatures::Ed25519KeyPair, user_id,
};
use serde_json::{Value as JsonValue, from_value, json, to_value, value::to_raw_value};
use tuwunel_core::{Result, config::Figment, implement, utils::result::NotFound};
use tuwunel_database::{keyval::KeyBuf, serialize_key};
use tuwunel_matrix::{EventTypeExt, PduEvent, room::state::resolution::StateMap};

use super::{SignedEvent, bob, remote};
use crate::{
	Services,
	rooms::timeline::Backfilled,
	test_utils::{
		Moves, Oldest, aggregate_count, alice, event_state, failed_read, fixture,
		held_through_write, joined_position, leaves, one_write, pdu_json, put_member_count_rule,
		put_predecessor_data, readable, receive, remote_create, remote_key, remote_signed,
		signed, state_pointer, state_with, timeline_room, with_field,
	},
};

/// A room this server follows from a remote creator, with a soft-failed join on
/// a branch.
///
/// The room's join rules went invite-only while a remote user's branch kept
/// them public, so the join that branch carries fails against the room's.
struct Branch {
	/// The create event and the creator's join, the creator's auth events.
	auth: [OwnedEventId; 2],

	/// The branch's join, which this server soft-failed.
	join: OwnedEventId,

	/// The public join rules the branch kept.
	public: OwnedEventId,

	/// The creator's change of the join rules to public on the branch, signed
	/// and not yet received.
	change: SignedEvent,
}

/// A room this server follows from a remote creator, its join rules public.
///
/// It holds what the creator needs to send the room's next events, so a test lays
/// down only the change it is about.
struct OpenRoom<'a> {
	room: &'a RoomId,

	/// Signs the creator's later events.
	key: Ed25519KeyPair,

	/// The create event and the creator's join, the creator's auth events.
	auth: [OwnedEventId; 2],

	/// The public join rules, the room's last event.
	public: OwnedEventId,
}

/// A member event for [`member_event`] to build: `sender` sets `target`'s
/// `membership` in `room`, following `prev`.
struct MemberEvent<'a> {
	room: &'a RoomId,
	sender: &'a UserId,
	target: &'a UserId,
	membership: &'a str,
	prev: &'a OwnedEventId,
	auth: &'a [&'a OwnedEventId],
	depth: u64,
	ts: u64,
}

/// The join rules change on a branch commits, in one write, its own row and
/// association, the branch's join it replays with the room's rebuilt count,
/// the room's new state, and the deletes of its soft-fail marker and withheld
/// candidate.
///
/// Every probe checks all of them at its row's first notification, so any of
/// them committed in a write of its own fails a probe.
#[tokio::test]
async fn an_accepted_branch_commits_its_replay_with_the_event() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!branch:remote.example");
	let Branch { change, .. } = branch(services, room).await?;
	let change_id = change.0.clone();
	let shortroomid = services.short.get_shortroomid(room).await?;
	let shorteventid = services
		.short
		.get_or_create_shorteventid(&change_id)
		.await?;

	let association = KeyBuf::from_slice(&shorteventid.to_be_bytes());
	let candidate = serialize_key((shortroomid, &*change_id, 0_u8))?;
	let before = state_pointer(services, room);

	services
		.pdu_metadata
		.mark_event_soft_failed(&change_id);

	services.db["roomid_softfailedsticky"].insert(&candidate, u64::MAX.to_be_bytes());

	let room_bytes = room.as_bytes();
	let event_bytes = change_id.as_bytes();
	let rows = [
		("eventid_pduid", KeyBuf::from_slice(event_bytes)),
		("shorteventid_shortstatehash", association.clone()),
		("roomuserid_joined", serialize_key((room, dave()))?),
		("roomid_joinedcount", KeyBuf::from_slice(room_bytes)),
		("roomid_shortstatehash", KeyBuf::from_slice(room_bytes)),
		("softfailedeventids", KeyBuf::from_slice(event_bytes)),
		("roomid_softfailedsticky", candidate.clone()),
	];

	let received = async {
		receive(services, remote(), room, change)
			.await
			.map(drop)
	};

	let seen = one_write(services, &rows, received, move |services| {
		let present = |map: &str, key: &[u8]| services.db[map].get_blocking(key).is_ok();
		let event_bytes = change_id.as_bytes();

		present("eventid_pduid", event_bytes)
			&& present("shorteventid_shortstatehash", &association)
			&& readable(services, "roomuserid_joined", (room, dave()))
			&& aggregate_count(services, "roomid_joinedcount", room) == Some(2)
			&& state_pointer(services, room) != before
			&& !present("softfailedeventids", event_bytes)
			&& !present("roomid_softfailedsticky", &candidate)
	})
	.await?;

	assert_eq!(seen, [Some(true); 7], "a row of the event's state outside its write");

	Ok(())
}

/// The change's `unsigned` names the join rules its own state replaced.
///
/// On the branch, the change replaces the public rules the join followed. The
/// room's current state holds the invite-only rules, which a read of the
/// room's state rather than the event's would name instead.
#[tokio::test]
async fn an_accepted_branch_fills_unsigned_from_its_own_state() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!unsigned:remote.example");
	let Branch { public, change, .. } = branch(services, room).await?;
	let change_id = change.0.clone();

	receive(services, remote(), room, change).await?;

	let stored = to_value(services.timeline.get_pdu_json(&change_id).await?)?;
	let unsigned = &stored["unsigned"];

	assert_eq!(
		unsigned["replaces_state"],
		json!(public),
		"the replaced join rules are the branch's"
	);

	assert_eq!(unsigned["prev_content"], json!({ "join_rule": "public" }), "with their content");
	assert_eq!(unsigned["prev_sender"], json!(bob()), "and their sender");

	Ok(())
}

/// An accepted event queues its room for its withheld sticky events to be
/// weighed again only when it moves the room's state.
///
/// Bob's message takes up the branch's soft-failed join, and resolution keeps
/// the room's state as it was; the branch's change of the join rules then moves
/// it. The fixture runs no workers, so the queue holds every room queued since it
/// was last taken.
#[tokio::test]
async fn an_accepted_event_queues_its_room_only_when_its_state_moves() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!requeued:remote.example");
	let Branch { auth, join, change, .. } = branch(services, room).await?;
	let adopting = message(room, bob(), &join, &auth.each_ref(), (5, 20));
	let key = remote_key(services, remote())?;
	let adopting = signed_by(&key, adopting)?;
	let adopting_id = adopting.0.clone();
	let before = state_pointer(services, room);
	let _seeded = services.sticky.take_queued().count();

	receive(services, remote(), room, adopting).await?;

	let kept = services.sticky.take_queued().count();

	receive(services, remote(), room, change).await?;

	let moved: Vec<_> = services.sticky.take_queued().collect();

	let placed = services.timeline.get_pdu_id(&adopting_id).await;

	assert!(placed.is_ok(), "the message is not accepted");
	assert_ne!(state_pointer(services, room), before, "the change kept the room's state");
	assert_eq!(kept, 0, "the message queued a room whose state it kept");
	assert_eq!(moved, [room.to_owned()], "the change did not queue its room once");

	Ok(())
}

/// The count of the room's new state stays unretired until its event's write
/// commits.
///
/// The state before the change and Dave's replayed join take later counts.
/// Holding the oldest keeps the retired frontier behind all three until then.
#[tokio::test]
async fn an_events_oldest_count_is_held_until_its_write() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!held:remote.example");
	let Branch { change, .. } = branch(services, room).await?;
	let shorteventid = services
		.short
		.get_or_create_shorteventid(&change.0)
		.await?;

	let moves = Moves {
		room_id: room,
		oldest: Oldest::Pointer,
		joined: Some(dave()),
	};

	let received = receive(services, remote(), room, change).map_ok(drop);
	let position = held_through_write(services, moves, received).await?;
	let before = event_state(services, shorteventid).map(|row| row.before);

	assert!(before > Some(position), "the state before the change is older than the room's");
	assert!(
		joined_position(services, room, dave()) > before,
		"the replay is older than both"
	);

	Ok(())
}

/// The count of a state set over the room's own stays unretired until its
/// event's write commits.
///
/// It is the one count the event's state takes: the state before the event is
/// stored already, and no member is replayed. The event is dated before the rules
/// it replaces, which a resolution of the two would keep.
#[tokio::test]
async fn an_extending_events_count_is_held_until_its_write() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!alone:remote.example");
	let open = open_room(services, room).await?;
	let before = state_pointer(services, room);
	let invite = open.rules("invite", &open.public, (4, 2))?;
	let moves = Moves {
		room_id: room,
		oldest: Oldest::Pointer,
		joined: None,
	};

	let received = receive(services, remote(), room, invite).map_ok(drop);
	let position = held_through_write(services, moves, received).await?;

	assert!(Some(position) > before, "the change kept the room's state");

	Ok(())
}

/// A replayed member whose event cannot be read refuses the change with the
/// read's error, writing none of its state and keeping its soft-fail marker.
///
/// Only the replay reads the join's short ID back to its event, so the refusal
/// comes from it, after the room's next state was resolved.
#[tokio::test]
async fn an_unreadable_replayed_member_refuses_the_event() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!refused:remote.example");
	let Branch { join, change, .. } = branch(services, room).await?;
	let change_id = change.0.clone();
	let short = services
		.short
		.get_or_create_shorteventid(&join)
		.await?;

	services.db["shorteventid_eventid"].insert(&short.to_be_bytes(), b"\xFF");
	services
		.pdu_metadata
		.mark_event_soft_failed(&change_id);

	let unreadable = services
		.short
		.get_eventid_from_short::<OwnedEventId>(short)
		.await
		.expect_err("the join's short ID must not read back");

	let before = state_pointer(services, room);
	let error = receive(services, remote(), room, change)
		.await
		.expect_err("the change must be refused");

	let appended = services.timeline.get_pdu_id(&change_id).await;
	let association = services
		.state
		.pdu_shortstatehash(&change_id)
		.await;

	let joined = services.state_cache.is_joined(dave(), room).await;
	let marked = services
		.pdu_metadata
		.is_event_soft_failed(&change_id)
		.await?;

	assert_eq!(error.to_string(), unreadable.to_string(), "the replay's read error");
	assert!(appended.is_missing(), "the change stays off the timeline");
	assert!(association.is_missing(), "with no state recorded");
	assert_eq!(state_pointer(services, room), before, "the room's state is unchanged");
	assert!(!joined, "the branch's join is not replayed");
	assert!(marked, "and the change keeps its soft-fail marker");

	Ok(())
}

/// A federated join counts its own member for push.
///
/// The replay skips Carol because the event applies her join. Alice's rule for
/// three joined members fires only if push includes Carol in the count.
#[tokio::test]
async fn a_federated_join_counts_its_own_member_for_push() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!count:remote.example");
	let (sign, [create, creator_join, public]) = signed_opening(services, room)?;
	let auth = [&create.0, &public.0];
	let local_join = sign(member(room, alice(), &public.0, &auth, (4, 4)))?;
	let remote_join = sign(member(room, carol(), &local_join.0, &auth, (5, 5)))?;

	services
		.users
		.create(alice(), Some("password"), None)
		.await?;

	timeline_room(services, room, [create, creator_join, public, local_join]).await?;
	put_member_count_rule(services, alice(), 3, &json!(["notify"])).await?;
	receive(services, remote(), room, remote_join).await?;

	let notified = services
		.pusher
		.notification_count(alice(), room)
		.await;

	assert_eq!(notified, 1, "the rule counts the joining member");

	Ok(())
}

/// A replay joining a local user puts them among the event's push recipients.
///
/// Alice's join followed the branch's public rules and soft-failed against the
/// room's invite-only ones. The change bringing the branch back replays it, and
/// her rule for two joined members, Bob and herself, notifies her of the change.
#[tokio::test]
async fn a_replayed_local_join_is_pushed_the_event() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, joiner) = (room_id!("!pushed:remote.example"), alice());

	services
		.users
		.create(joiner, Some("password"), None)
		.await?;

	let Branch { change, .. } = branch_of(services, room, joiner).await?;

	put_member_count_rule(services, joiner, 2, &json!(["notify"])).await?;
	receive(services, remote(), room, change).await?;

	let joined = services.state_cache.is_joined(joiner, room).await;

	let notified = services
		.pusher
		.notification_count(joiner, room)
		.await;

	assert!(joined, "the replay joins Alice");
	assert_eq!(notified, 1, "and she is pushed the change");

	Ok(())
}

/// A local user's first join, arriving over federation, copies the
/// predecessor's account data once, keyed by the join's own count.
///
/// The replay leaves the joining member to the event, so the user's account
/// data lock is taken once; a replay applying the join too would wait on it.
#[tokio::test]
async fn a_federated_first_join_copies_once_at_its_count() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, predecessor) = (room_id!("!successor:remote.example"), room_id!("!old:localhost"));
	let key = remote_key(services, remote())?;
	let sign = |event| signed_by(&key, event);
	let create = json!({
		"type": "m.room.create",
		"state_key": "",
		"content": {
			"room_version": "11",
			"predecessor": { "room_id": predecessor, "event_id": "$tombstone" },
		},
		"room_id": room,
		"sender": bob(),
		"origin_server_ts": 1,
		"depth": 1,
		"prev_events": [],
		"auth_events": [],
	});

	let create = sign(create)?;
	let [creator_join, public] = opened(&sign, room, &create.0)?;
	let join = member(room, alice(), &public.0, &[&create.0, &public.0], (4, 4));
	let join = signed(services, &RoomVersionId::V11, join)?;
	let join_id = join.0.clone();

	services
		.users
		.create(alice(), Some("password"), None)
		.await?;

	timeline_room(services, room, [create, creator_join, public]).await?;
	put_predecessor_data(services, predecessor, alice()).await?;
	receive(services, remote(), room, join).await?;

	let count = services
		.timeline
		.get_pdu_count(&join_id)
		.await?
		.into_unsigned();

	let joined = services
		.state_cache
		.is_joined(alice(), room)
		.await;

	let copied =
		readable(services, "roomuserdataid_accountdata", (Some(room), alice(), count, "m.tag"));

	assert!(joined, "the join applies");
	assert!(copied, "the tags copy at the join's count");

	Ok(())
}

/// A message following a soft-failed prev whose marker cannot be read is
/// refused with the read's error, with nothing of its write committed.
///
/// Read as unmarked, the prev would not send the message through resolution,
/// so the message would be accepted without moving the room's state.
#[tokio::test]
async fn a_message_over_an_unreadable_prev_marker_is_refused() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!prev:remote.example");
	let Branch { join, change, .. } = branch(services, room).await?;
	let key = remote_key(services, remote())?;
	let message = json!({
		"type": "m.room.message",
		"content": { "msgtype": "m.text", "body": "after the join" },
		"room_id": room,
		"sender": bob(),
		"origin_server_ts": 20,
		"depth": 5,
		"prev_events": [join],
		"auth_events": change.1["auth_events"],
	});

	let message = signed_by(&key, message)?;
	let message_id = message.0.clone();
	let before = leaves(services, room).await;
	let state_before = state_pointer(services, room);

	services.event_handler.prev_marker.fail();

	let error = receive(services, remote(), room, message)
		.await
		.expect_err("the prev's marker read must refuse it");

	let appended = services.timeline.get_pdu_id(&message_id).await;
	let association = services
		.state
		.pdu_shortstatehash(&message_id)
		.await;

	assert_eq!(error.to_string(), failed_read().to_string(), "the prev marker's read error");
	assert!(appended.is_missing(), "the message stays off the timeline");
	assert!(association.is_missing(), "with no state recorded");
	assert_eq!(state_pointer(services, room), state_before, "the room's state is unchanged");
	assert_eq!(leaves(services, room).await, before, "and its frontier");

	Ok(())
}

/// Only a prev withheld as soft-failed, marked and off the timeline, sends its
/// child through resolution.
///
/// A marker beside a timeline row, which separate promotion and clearing
/// writes could once leave, counts for nothing.
#[tokio::test]
async fn a_marker_beside_a_timeline_row_adopts_nothing() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!adopts:remote.example");
	let Branch { join, public, .. } = branch(services, room).await?;
	let child = |id: &EventId, prev: &OwnedEventId| -> Result<PduEvent> {
		let child = pdu_json(id, room, bob(), "m.room.message", &json!({ "body": "child" }));

		Ok(from_value(with_field(child, "prev_events", json!([prev])))?)
	};

	let handler = &services.event_handler;
	let of_join = child(event_id!("$of_join:remote.example"), &join)?;
	let of_public = child(event_id!("$of_public:remote.example"), &public)?;
	let adopts_unmarked = handler.adopts_soft_failed(&of_public).await?;
	let state_lock = services.state.mutex.lock(room).await;

	services
		.pdu_metadata
		.mark_event_soft_failed(&public);

	drop(state_lock);

	assert!(handler.adopts_soft_failed(&of_join).await?, "a withheld prev adopts");
	assert!(!adopts_unmarked, "an accepted prev does not");
	assert!(!handler.adopts_soft_failed(&of_public).await?, "nor one marked beside its row");

	Ok(())
}

async fn branch(services: &Services, room: &RoomId) -> Result<Branch> {
	branch_of(services, room, dave()).await
}

/// Signs the opening of a room Bob created, with the signer for his server's
/// later events.
///
/// The signer owns the key, so a test signs its own events in the room with it.
fn signed_opening(
	services: &Services,
	room: &RoomId,
) -> Result<(impl Fn(JsonValue) -> Result<SignedEvent> + use<>, [SignedEvent; 3])> {
	let (key, opening) = keyed_opening(services, room)?;
	let sign = move |event| signed_by(&key, event);

	Ok((sign, opening))
}

fn keyed_opening(
	services: &Services,
	room: &RoomId,
) -> Result<(Ed25519KeyPair, [SignedEvent; 3])> {
	let key = remote_key(services, remote())?;
	let sign = |event| signed_by(&key, event);
	let opening = created(&sign, room)?;

	Ok((key, opening))
}

/// Signs Bob's create event for `room`, then what [`opened`] signs after it.
///
/// The three come back in that order, the room's opening as every test that
/// starts from a stock create event lays it down.
fn created<Sign>(sign: &Sign, room: &RoomId) -> Result<[SignedEvent; 3]>
where
	Sign: Fn(JsonValue) -> Result<SignedEvent>,
{
	let create = sign(remote_create(room, bob()))?;
	let [creator_join, public] = opened(sign, room, &create.0)?;

	Ok([create, creator_join, public])
}

/// Lays down a [`Branch`] room under `room`, soft-failing `joiner`'s join.
///
/// The creator's join rules turn public, then invite-only. The joiner's join
/// following the public rules then fails against the invite-only ones, and the
/// change returned, following that join, sets them public again later. A local
/// joiner's join is signed by this server.
async fn branch_of(services: &Services, room: &RoomId, joiner: &UserId) -> Result<Branch> {
	let origin = remote();
	let (sign, [create, creator_join, public]) = signed_opening(services, room)?;
	let auth = [create.0.clone(), creator_join.0.clone()];
	let creator_auth = auth.each_ref();
	let invite = sign(join_rules(room, "invite", &public.0, creator_auth, (4, 10)))?;
	let public_id = public.0.clone();
	let join = member(room, joiner, &public_id, &[&auth[0], &public_id], (4, 11));
	let join = match services.globals.user_is_local(joiner) {
		| true => signed(services, &RoomVersionId::V11, join)?,
		| false => sign(join)?,
	};

	let join_id = join.0.clone();
	let change = sign(join_rules(room, "public", &join_id, creator_auth, (5, 30)))?;

	timeline_room(services, room, [create, creator_join, public, invite]).await?;
	receive(services, origin, room, join).await?;

	let soft_failed = services
		.pdu_metadata
		.is_event_soft_failed(&join_id)
		.await?;

	assert!(soft_failed, "the branch's join is soft-failed");

	Ok(Branch {
		auth,
		join: join_id,
		public: public_id,
		change,
	})
}

async fn open_room<'a>(services: &Services, room: &'a RoomId) -> Result<OpenRoom<'a>> {
	let (key, events) = keyed_opening(services, room)?;
	let [create, creator_join, public] = events
		.each_ref()
		.map(|(event_id, _)| event_id.clone());

	timeline_room(services, room, events).await?;

	Ok(OpenRoom {
		room,
		key,
		auth: [create, creator_join],
		public,
	})
}

#[implement(OpenRoom, generics = "<'a>", params = "<'a>")]
fn rules(&self, rule: &str, prev: &OwnedEventId, at: (u64, u64)) -> Result<SignedEvent> {
	self.signed(join_rules(self.room, rule, prev, self.auth.each_ref(), at))
}

#[implement(OpenRoom, generics = "<'a>", params = "<'a>")]
fn signed(&self, event: JsonValue) -> Result<SignedEvent> { signed_by(&self.key, event) }

fn signed_by(key: &Ed25519KeyPair, event: JsonValue) -> Result<SignedEvent> {
	remote_signed(remote(), key, &RoomVersionId::V11, event)
}

async fn with_rules(
	services: &Services,
	room: &RoomId,
	rules: &OwnedEventId,
) -> Result<StateMap<OwnedEventId>> {
	let rules_key = StateEventType::RoomJoinRules.with_state_key("");
	let current = services
		.state
		.get_room_shortstatehash(room)
		.await?;

	state_with(services, current, [(rules_key, rules.clone())]).await
}

/// Signs the creator's join of `room` following `create`, then the creator's
/// change of its join rules to public.
///
/// The join rules change takes the creator's join as both its predecessor and
/// one of its authorization events.
fn opened<Sign>(sign: &Sign, room: &RoomId, create: &OwnedEventId) -> Result<[SignedEvent; 2]>
where
	Sign: Fn(JsonValue) -> Result<SignedEvent>,
{
	let creator_join = sign(member(room, bob(), create, &[create], (2, 2)))?;
	let creator_auth = [create, &creator_join.0];
	let public = sign(join_rules(room, "public", &creator_join.0, creator_auth, (3, 3)))?;

	Ok([creator_join, public])
}

fn member(
	room: &RoomId,
	user: &UserId,
	prev: &OwnedEventId,
	auth: &[&OwnedEventId],
	(depth, ts): (u64, u64),
) -> JsonValue {
	member_event(MemberEvent {
		room,
		sender: user,
		target: user,
		membership: "join",
		prev,
		auth,
		depth,
		ts,
	})
}

/// Builds the member event `event` describes, setting the target's membership.
///
/// The event is left unsigned: the caller signs it with the key of the server
/// it stands for.
fn member_event(
	MemberEvent {
		room,
		sender,
		target,
		membership,
		prev,
		auth,
		depth,
		ts,
	}: MemberEvent<'_>,
) -> JsonValue {
	json!({
		"type": "m.room.member",
		"state_key": target,
		"content": { "membership": membership },
		"room_id": room,
		"sender": sender,
		"origin_server_ts": ts,
		"depth": depth,
		"prev_events": [prev],
		"auth_events": auth,
	})
}

fn message(
	room: &RoomId,
	sender: &UserId,
	prev: &OwnedEventId,
	auth: &[&OwnedEventId],
	(depth, ts): (u64, u64),
) -> JsonValue {
	json!({
		"type": "m.room.message",
		"content": { "msgtype": "m.text", "body": "hello" },
		"room_id": room,
		"sender": sender,
		"origin_server_ts": ts,
		"depth": depth,
		"prev_events": [prev],
		"auth_events": auth,
	})
}

fn redaction(
	room: &RoomId,
	sender: &UserId,
	redacts: &OwnedEventId,
	prev: &OwnedEventId,
	auth: &[&OwnedEventId],
	(depth, ts): (u64, u64),
) -> JsonValue {
	json!({
		"type": "m.room.redaction",
		"content": { "redacts": redacts },
		"room_id": room,
		"sender": sender,
		"origin_server_ts": ts,
		"depth": depth,
		"prev_events": [prev],
		"auth_events": auth,
	})
}

fn join_rules(
	room: &RoomId,
	rule: &str,
	prev: &OwnedEventId,
	auth: [&OwnedEventId; 2],
	(depth, ts): (u64, u64),
) -> JsonValue {
	json!({
		"type": "m.room.join_rules",
		"state_key": "",
		"content": { "join_rule": rule },
		"room_id": room,
		"sender": bob(),
		"origin_server_ts": ts,
		"depth": depth,
		"prev_events": [prev],
		"auth_events": auth,
	})
}

#[tracing::instrument(level = "debug", skip_all)]
async fn backfill(
	services: &Services,
	room: &RoomId,
	(_, event): SignedEvent,
) -> Result<Backfilled> {
	let pdu = to_raw_value(&event)?;

	services
		.timeline
		.backfill_pdu(room, remote(), pdu)
		.await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn stored(services: &Services, event_id: &EventId) -> Result<JsonValue> {
	let json = services.timeline.get_pdu_json(event_id).await?;

	Ok(to_value(json)?)
}

fn carol() -> &'static UserId { user_id!("@carol:remote.example") }

fn dave() -> &'static UserId { user_id!("@dave:remote.example") }
