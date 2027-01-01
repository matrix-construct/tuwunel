//! Tests user authorization decisions against seeded room state.
//!
//! The fixtures exercise redaction boundaries with real service storage and
//! verify that authority does not cross room identities.

use futures::StreamExt;
use ruma::{
	EventId, OwnedEventId, RoomId, UserId, event_id,
	events::{
		StateEventType,
		room::{history_visibility::HistoryVisibility, member::MembershipState},
	},
	room_id, user_id,
};
use serde_json::{Value, json};
use tuwunel_core::{Result, config::Figment};
use tuwunel_database::Json;
use tuwunel_matrix::{PduCount, PduId, RawPduId, room::state::resolution::StateMap};

use crate::{
	Services,
	rooms::{
		short::{ShortRoomId, ShortStateHash},
		state_cache::MembershipUpdate,
	},
	test_utils::{
		fixture, manifold_fixture, membership_update, pdu_json, save_event_state,
		save_room_state, state_cell, with_state_key,
	},
};

mod departure_view;
mod unreadable_state;

type StateEvent<'a> = (u64, &'a EventId, &'a str, &'a str, Value);

type Message<'a> = (ShortRoomId, &'a RoomId, u64, &'a EventId);

type Membership<'a> = (&'a RoomId, &'a UserId, MembershipState, u64);

struct Ids {
	room: &'static RoomId,
	foreign: &'static RoomId,
	owner: &'static UserId,
	author: &'static UserId,
	peer: &'static UserId,
	bystander: &'static UserId,
	create: &'static EventId,
	local_event: &'static EventId,
	foreign_event: &'static EventId,
	acl: &'static EventId,
	own_event: &'static EventId,
	unknown: &'static EventId,
}

#[tokio::test]
async fn redaction_authority_does_not_cross_room_boundaries() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	let ids = seed(services).await?;

	for federation in [false, true] {
		for sender in [ids.owner, ids.author, ids.peer] {
			assert!(
				!services
					.state_accessor
					.user_can_redact(ids.foreign_event, sender, ids.room, federation)
					.await?
			);
		}

		for (sender, allowed) in [(ids.owner, true), (ids.author, true), (ids.peer, federation)] {
			let can_redact = services
				.state_accessor
				.user_can_redact(ids.local_event, sender, ids.room, federation)
				.await?;

			assert_eq!(can_redact, allowed);
		}

		assert!(
			services
				.state_accessor
				.user_can_redact(ids.unknown, ids.owner, ids.room, federation)
				.await?
		);
	}

	let judged = async |target, sender, federation| {
		services
			.state_accessor
			.user_can_redact(target, sender, ids.room, federation)
			.await
			.ok()
	};

	let (local, federated) = (false, true);
	let requested = |target, sender| judged(target, sender, local);
	let received = |target, sender| judged(target, sender, federated);

	let admin = &services.globals.server_user;

	// An admin's power ends at the events of this server's users.
	for (target, expected) in [(ids.own_event, true), (ids.local_event, false)] {
		assert_eq!(requested(target, admin).await, Some(expected), "{target} by admin");
	}

	assert_eq!(requested(ids.own_event, ids.bystander).await, Some(false), "by another");

	// A request for either is refused; a received redaction of an ACL is not.
	for (target, applies) in [(ids.create, false), (ids.acl, true)] {
		assert_eq!(requested(target, ids.owner).await, None, "{target} by request");
		assert_eq!(received(target, ids.owner).await, Some(applies), "{target} received");
		assert_eq!(received(target, ids.peer).await, Some(false), "{target} by a peer");
	}

	Ok(())
}

#[tokio::test]
async fn equal_hash_state_delta_is_empty() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let ids = seed(services).await?;
	let hash = services
		.state
		.get_room_shortstatehash(ids.room)
		.await?;

	let added: Vec<_> = services
		.state_accessor
		.state_added_keyed((hash, hash))
		.collect()
		.await;

	assert_eq!(added, [], "a state adds entries to itself");

	Ok(())
}

/// An event without recorded state is judged by the room's current state, and
/// one whose recorded state cannot be read is hidden.
///
/// A message stored without a snapshot, as a backfilled event is, sits in a
/// room that sets no history visibility, so history defaults to `shared`. The
/// owner and a member who left after it see it and a never-member does not,
/// while in a room with no state at all nobody does.
#[tokio::test]
async fn snapshotless_event_is_judged_by_current_state() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!snapshotless:localhost");
	let stateless = room_id!("!stateless:localhost");
	let owner = user_id!("@owner:localhost");
	let member = user_id!("@member:localhost");
	let stranger = user_id!("@stranger:localhost");
	let create = event_id!("$create:localhost");
	let join = event_id!("$join:localhost");
	let leave = event_id!("$leave:localhost");
	let message = event_id!("$message:localhost");
	let orphan = event_id!("$orphan:localhost");
	let unreadable = event_id!("$unreadable:localhost");
	let shortroomid = services
		.short
		.get_or_create_shortroomid(room)
		.await?;

	let stateless_shortroomid = services
		.short
		.get_or_create_shortroomid(stateless)
		.await?;

	let owner_key = owner.as_str();
	let member_key = member.as_str();
	let create_content = json!({ "creator": owner, "room_version": "10" });
	let state_events = [
		(1, create, "m.room.create", "", create_content),
		(2, join, "m.room.member", owner_key, json!({ "membership": "join" })),
		(4, leave, "m.room.member", member_key, json!({ "membership": "leave" })),
	];

	store_state(services, shortroomid, room, owner, &state_events);

	let content = json!({ "msgtype": "m.text", "body": "no snapshot" });
	let messages = [
		(shortroomid, room, 3, message),
		(stateless_shortroomid, stateless, 1, orphan),
		(shortroomid, room, 5, unreadable),
	];

	store_messages(services, owner, &content, &messages);

	let shorteventid = services
		.short
		.get_or_create_shorteventid(unreadable)
		.await?;

	services.db["shorteventid_shortstatehash"].insert(&shorteventid.to_be_bytes(), [0xFF_u8]);

	save_room_state(services, room, &state_of(&state_events)).await?;

	let memberships = [
		(room, member, MembershipState::Join, 2),
		(room, member, MembershipState::Leave, 4),
		(stateless, owner, MembershipState::Join, 1),
	];

	set_memberships(services, owner, memberships).await?;

	let accessor = &services.state_accessor;
	let message = services.timeline.get_pdu(message).await?;
	let orphan = services.timeline.get_pdu(orphan).await?;
	let unreadable = services.timeline.get_pdu(unreadable).await?;

	assert!(accessor.user_can_see_event(owner, &message).await, "a member loses the event");
	assert!(
		accessor
			.user_can_see_event(member, &message)
			.await,
		"a departed member loses history from before they left"
	);

	assert!(
		!accessor
			.user_can_see_event(stranger, &message)
			.await,
		"a never-member sees the event"
	);

	assert!(
		!accessor.user_can_see_event(owner, &orphan).await,
		"an event in a room without state is visible"
	);

	assert!(
		!accessor
			.user_can_see_event(owner, &unreadable)
			.await,
		"an event whose state cannot be read is judged by later state"
	);

	let message_seen = accessor
		.try_user_can_see_event(owner, &message)
		.await?;

	assert!(message_seen, "a member loses the event");

	let history_seen = accessor
		.try_user_can_see_event(member, &message)
		.await?;

	assert!(history_seen, "a departed member loses earlier history");

	let stranger_seen = accessor
		.try_user_can_see_event(stranger, &message)
		.await?;

	assert!(!stranger_seen, "a never-member sees the event");

	let orphan_seen = accessor
		.try_user_can_see_event(owner, &orphan)
		.await?;

	assert!(!orphan_seen, "a room without state is a failed read");

	let unreadable = accessor
		.try_user_can_see_event(owner, &unreadable)
		.await;

	assert!(unreadable.is_err(), "a failed read is a denial");

	Ok(())
}

/// A change of history visibility is judged under the value it sets as well,
/// once the timeline accepted it.
///
/// An opening from `joined` to `world_readable` with its own recorded state is
/// visible to a never-member. The same event without a timeline position, as a
/// soft-failed one has, stays hidden. If its position cannot be decoded,
/// `try_user_can_see_event` returns an error and `user_can_see_event` false.
#[tokio::test]
async fn history_visibility_change_is_judged_by_the_value_it_sets() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!opening:localhost");
	let owner = user_id!("@owner:localhost");
	let stranger = user_id!("@stranger:localhost");
	let create = event_id!("$create:localhost");
	let join = event_id!("$join:localhost");
	let closed = event_id!("$closed:localhost");
	let opened = event_id!("$opened:localhost");
	let unaccepted = event_id!("$unaccepted:localhost");
	let damaged = event_id!("$damaged:localhost");
	let shortroomid = services
		.short
		.get_or_create_shortroomid(room)
		.await?;

	let create_content = json!({ "creator": owner, "room_version": "10" });
	let joined = json!({ "history_visibility": "joined" });
	let state_events = [
		(1, create, "m.room.create", "", create_content),
		(2, join, "m.room.member", owner.as_str(), json!({ "membership": "join" })),
		(3, closed, "m.room.history_visibility", "", joined),
	];

	store_state(services, shortroomid, room, owner, &state_events);

	let before = state_of(&state_events);
	let world_readable = json!({ "history_visibility": "world_readable" });
	let opening = |id| {
		with_state_key(
			pdu_json(id, room, owner, "m.room.history_visibility", &world_readable),
			"",
		)
	};

	store(services, shortroomid, 4, opened, &opening(opened));
	outlier(services, unaccepted, &opening(unaccepted));
	outlier(services, damaged, &opening(damaged));
	services.db["eventid_pduid"].insert(damaged.as_bytes(), [0xFF_u8]);

	for id in [opened, unaccepted, damaged] {
		save_event_state(services, id, room, &before).await?;
	}

	let accessor = &services.state_accessor;
	let opened = services.timeline.get_pdu(opened).await?;
	let unaccepted = services
		.timeline
		.get_outlier_pdu(unaccepted)
		.await?;

	let damaged = services.timeline.get_outlier_pdu(damaged).await?;

	assert!(
		accessor
			.try_user_can_see_event(stranger, &opened)
			.await?,
		"the opening is hidden from a never-member"
	);

	assert!(
		!accessor
			.try_user_can_see_event(stranger, &unaccepted)
			.await?,
		"an opening the timeline never accepted vouched for itself"
	);

	assert!(
		accessor
			.try_user_can_see_event(stranger, &damaged)
			.await
			.is_err(),
		"a damaged position read as a denial"
	);

	assert!(
		!accessor
			.user_can_see_event(stranger, &damaged)
			.await,
		"a damaged position granted the opening"
	);

	Ok(())
}

#[tokio::test]
async fn visibility_resolves_the_event_state_once() -> Result {
	let Some((fixture, seeded)) = manifold_fixture().await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let accessor = &services.state_accessor;
	let (alice, dave) = (user_id!("@alice:localhost"), user_id!("@dave:localhost"));
	let opening = event_id!("$opening");
	let content = json!({ "history_visibility": "shared" });
	let pdu = pdu_json(opening, &seeded.room_id, alice, "m.room.history_visibility", &content);
	let shortroomid = services
		.short
		.get_shortroomid(&seeded.room_id)
		.await?;

	store(services, shortroomid, 1, opening, &with_state_key(pdu, ""));

	let message = services.timeline.get_pdu(&seeded.message).await?;
	let change = services.timeline.get_pdu(opening).await?;
	let sent = services
		.short
		.get_shorteventid(&seeded.message)
		.await?;

	let opened = services
		.short
		.get_or_create_shorteventid(opening)
		.await?;

	let tried = async |user_id, event| -> Result<(usize, bool)> {
		let (resolved, sees) = accessor
			.resolutions(accessor.try_user_can_see_event(user_id, event))
			.await;

		Ok((resolved, sees?))
	};

	let base = seeded.record_first(services, [sent, opened]);

	for (user_id, sees) in [(alice, true), (dave, false)] {
		let answer = accessor
			.resolutions(accessor.user_can_see_event(user_id, &message))
			.await;

		let tried = tried(user_id, &message).await?;

		assert_eq!(answer, (1, sees), "whether {user_id} sees the message at {base}");
		assert_eq!(tried, (1, sees), "the same, keeping a failed read apart");
	}

	let visibility = accessor
		.history_visibility_at(&seeded.message)
		.await;

	assert_eq!(visibility, Some(HistoryVisibility::Joined), "the visibility at {base}");

	// The value the change sets is judged by the same state a second time.
	let tried = tried(dave, &change).await?;

	assert_eq!(tried, (1, false), "whether {dave} sees the change at {base}");

	Ok(())
}

async fn seed(services: &Services) -> Result<Ids> {
	let ids = Ids {
		room: room_id!("!redaction:localhost"),
		foreign: room_id!("!other:localhost"),
		owner: user_id!("@owner:localhost"),
		author: user_id!("@author:remote.invalid"),
		peer: user_id!("@peer:remote.invalid"),
		bystander: user_id!("@bystander:localhost"),
		create: event_id!("$create:localhost"),
		local_event: event_id!("$local:localhost"),
		foreign_event: event_id!("$foreign:localhost"),
		acl: event_id!("$acl:localhost"),
		own_event: event_id!("$own:localhost"),
		unknown: event_id!("$unknown:localhost"),
	};

	let content = json!({
		"creator": ids.owner, "room_version": "10",
	});

	let create =
		with_state_key(pdu_json(ids.create, ids.room, ids.owner, "m.room.create", &content), "");

	services.db["eventid_outlierpdu"].raw_put(ids.create, Json(create));
	let content = json!({
		"allow": ["*"], "deny": [], "allow_ip_literals": false,
	});

	let acl =
		with_state_key(pdu_json(ids.acl, ids.room, ids.owner, "m.room.server_acl", &content), "");

	services.db["eventid_outlierpdu"].raw_put(ids.acl, Json(acl));

	for (id, room) in [(ids.local_event, ids.room), (ids.foreign_event, ids.foreign)] {
		let content = json!({
			"msgtype": "m.text", "body": "preserve this message",
		});

		let pdu = pdu_json(id, room, ids.author, "m.room.message", &content);

		outlier(services, id, &pdu);
	}

	let content = json!({ "msgtype": "m.text", "body": "a local user's" });
	let own = pdu_json(ids.own_event, ids.room, ids.owner, "m.room.message", &content);

	outlier(services, ids.own_event, &own);

	save_create_state(services, ids.create, ids.room, ids.create).await?;

	Ok(ids)
}

/// Records a state holding a room's create event alone as the state before an
/// event.
///
/// It becomes the room's current state too, so a test that needs another one saves
/// it afterwards.
async fn save_create_state(
	services: &Services,
	event_id: &EventId,
	room_id: &RoomId,
	create: &EventId,
) -> Result<ShortStateHash> {
	let created = state_cell(&StateEventType::RoomCreate, "", create);

	save_event_state(services, event_id, room_id, &[created].into()).await
}

fn store_state(
	services: &Services,
	shortroomid: ShortRoomId,
	room_id: &RoomId,
	sender: &UserId,
	events: &[StateEvent<'_>],
) {
	for (count, id, kind, state_key, content) in events {
		let pdu = with_state_key(pdu_json(id, room_id, sender, kind, content), state_key);

		store(services, shortroomid, *count, id, &pdu);
	}
}

fn store_messages(
	services: &Services,
	sender: &UserId,
	content: &Value,
	messages: &[Message<'_>],
) {
	for &(shortroomid, room_id, count, id) in messages {
		let pdu = pdu_json(id, room_id, sender, "m.room.message", content);

		store(services, shortroomid, count, id, &pdu);
	}
}

fn state_of<'a, Events>(events: Events) -> StateMap<OwnedEventId>
where
	Events: IntoIterator<Item = &'a StateEvent<'a>>,
{
	events
		.into_iter()
		.map(|&(_, id, kind, state_key, _)| state_cell(&kind.into(), state_key, id))
		.collect()
}

async fn set_memberships<'a, Memberships>(
	services: &Services,
	sender: &UserId,
	memberships: Memberships,
) -> Result
where
	Memberships: IntoIterator<Item = Membership<'a>>,
{
	for (room_id, user_id, membership, count) in memberships {
		let update = MembershipUpdate {
			sender,
			update_joined_count: false,
			..membership_update(room_id, user_id, membership, count)
		};

		services
			.state_cache
			.update_membership(update)
			.await?;
	}

	Ok(())
}

fn store(services: &Services, shortroomid: ShortRoomId, count: u64, id: &EventId, pdu: &Value) {
	let pdu_id: RawPduId = PduId {
		shortroomid,
		count: PduCount::Normal(count),
	}
	.into();

	services.db["eventid_pduid"].insert(id.as_bytes(), pdu_id.as_bytes());
	services.db["pduid_pdu"].raw_put(pdu_id, Json(pdu));
}

fn outlier(services: &Services, id: &EventId, pdu: &Value) {
	services.db["eventid_outlierpdu"].raw_put(id, Json(pdu));
}
