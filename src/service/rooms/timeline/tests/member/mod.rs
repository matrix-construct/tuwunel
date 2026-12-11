//! A member event's transition, its account data copies and the room state it
//! installs commit in the event's own write.
//!
//! Each watched row's probe reads the event's mapping when the row first
//! notifies, so a row written ahead of the event fails it. A probe on the
//! event's mapping reads every watched row when the event's write first
//! notifies, so a row written after the event still holds its earlier value
//! there and fails that probe.

use std::{
	fmt::Debug,
	iter::once,
	pin::pin,
	sync::{Arc, OnceLock},
	task::Wake,
};

use ruma::{
	CanonicalJsonObject, RoomId, RoomVersionId, UserId, event_id,
	events::{
		GlobalAccountDataEventType, RoomAccountDataEventType, StateEventType,
		push_rules::PushRulesEvent,
		room::{
			create::{PreviousRoom, RoomCreateEventContent},
			join_rules::{JoinRule, RoomJoinRulesEventContent},
			member::MembershipState,
		},
	},
	push::{AnyPushRuleRef, RuleKind},
	room_id, user_id,
};
use serde::Serialize;
use serde_json::{Value as JsonValue, from_value, json};
use tuwunel_core::{Result, config::Figment};
use tuwunel_database::serialize_key;
use tuwunel_matrix::pdu::{PduBuilder, PduEvent};

use super::{
	RoomMutexGuard,
	at_write::{arm_watcher, assert_mapped, mapping_probes},
};
use crate::{
	Services,
	test_utils::{fixture, membership, pdu_json, put_predecessor_data, with_state_key},
};

/// A watched row: its map's name and its key.
///
/// The key is serialized as the map stores it, so it serves both the row's
/// watcher and a read of its value.
type Row = (&'static str, Vec<u8>);

/// A watched row with the value it held before the append, if any.
type RowSnapshot = (Row, Option<Vec<u8>>);

/// An event the test builds and appends: its content, sender and room.
///
/// For a member event the target is the builder's state key, which a kick's or
/// an invite's sender differs from.
struct Sent<'a> {
	builder: PduBuilder,
	sender: &'a UserId,
	room: &'a RoomId,
}

/// Records, when the event's mapping first notifies, the watched rows that
/// still hold the value they held before the append.
///
/// A row its transition writes after the event's own write is unchanged then.
struct MappingProbe {
	services: Arc<Services>,
	rows: Vec<RowSnapshot>,
	unchanged: OnceLock<Vec<&'static str>>,
}

/// A first join into a successor room commits its membership rows, the room's
/// count, the once-joined marker, its three account data copies and the room's
/// state in the join's own write.
///
/// The copies carry the predecessor's tags, list the room beside its
/// predecessor in `m.direct`, and copy the room push rule.
#[tokio::test]
async fn a_join_commits_its_transition_copies_and_state_in_its_write() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, old) = (room_id!("!successor:localhost"), room_id!("!predecessor:localhost"));
	let (creator, alice) = (user_id!("@creator:localhost"), user_id!("@alice:localhost"));

	created(services, room, creator, JoinRule::Public, Some(old)).await?;
	put_predecessor_data(services, old, alice).await?;

	let state_lock = services.state.mutex.lock(room).await;
	let global = None::<&RoomId>;
	let rows = [
		row("roomuserid_joined", (room, alice))?,
		room_row("roomid_joinedcount", room),
		row("roomuseroncejoinedids", (alice, room))?,
		row("roomusertype_roomuserdataid", (Some(room), alice, "m.tag"))?,
		row("roomusertype_roomuserdataid", (global, alice, "m.direct"))?,
		row("roomusertype_roomuserdataid", (global, alice, "m.push_rules"))?,
		room_row("roomid_shortstatehash", room),
	];

	let join = Sent::member(room, alice, alice, MembershipState::Join);

	in_one_write(services, join, &rows, &state_lock).await?;

	let tags: JsonValue = services
		.account_data
		.get_room(room, alice, RoomAccountDataEventType::Tag)
		.await?;

	let direct: JsonValue = services
		.account_data
		.get_global(alice, GlobalAccountDataEventType::Direct)
		.await?;

	let rules: PushRulesEvent = services
		.account_data
		.get_global(alice, GlobalAccountDataEventType::PushRules)
		.await?;

	let rule = rules.content.global.get(RuleKind::Room, room);

	assert_eq!(tags["content"], json!({ "tags": { "u.work": {} } }), "the tags copied");
	assert_eq!(direct["content"]["@bob:localhost"], json!([old, room]), "listed beside it");
	assert!(matches!(rule, Some(AnyPushRuleRef::Room(_))), "the rule copied");

	Ok(())
}

/// An invite, a kick that forgets the room and a knock each commit their
/// membership rows, the room's invited, joined or knocked member count, and the
/// room's state in the event's own write.
///
/// Alice joins between the invite and the kick, so the kick removes a joined
/// member and forgets the room on her behalf.
#[tokio::test]
async fn an_invite_a_kick_and_a_knock_each_commit_in_their_write() -> Result {
	let Some(fixture) =
		fixture(Figment::new().merge(("rooms.forget_forced_upon_leave", true))).await?
	else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!members:localhost");
	let (creator, alice) = (user_id!("@creator:localhost"), user_id!("@alice:localhost"));
	let dave = user_id!("@dave:localhost");

	created(services, room, creator, JoinRule::Knock, None).await?;

	let state_lock = services.state.mutex.lock(room).await;
	let invited = [
		row("userroomid_invitestate", (alice, room))?,
		row("roomuserid_invitecount", (room, alice))?,
		room_row("roomid_invitedcount", room),
		room_row("roomid_shortstatehash", room),
	];

	let invite = Sent::member(room, creator, alice, MembershipState::Invite);

	in_one_write(services, invite, &invited, &state_lock).await?;

	let join = membership(alice, MembershipState::Join);

	services
		.timeline
		.build_and_append_pdu(join, alice, room, &state_lock)
		.await?;

	let kicked = [
		row("userroomid_leftstate", (alice, room))?,
		row("roomuserid_leftcount", (room, alice))?,
		room_row("roomid_joinedcount", room),
		room_row("roomid_shortstatehash", room),
	];

	let kick = Sent::member(room, creator, alice, MembershipState::Leave);

	in_one_write(services, kick, &kicked, &state_lock).await?;

	let knocked = [
		row("userroomid_knockedstate", (dave, room))?,
		row("roomuserid_knockedcount", (room, dave))?,
		room_row("roomid_knockedcount", room),
		room_row("roomid_shortstatehash", room),
	];

	let knock = Sent::member(room, dave, dave, MembershipState::Knock);

	in_one_write(services, knock, &knocked, &state_lock).await?;

	let cache = &services.state_cache;

	assert!(cache.is_forgotten(alice, room).await?, "the kick forgot the room");
	assert!(cache.is_knocked(dave, room).await, "the knock recorded");

	Ok(())
}

/// An undecodable member event commits with its room state and no membership
/// row.
///
/// The append returns the decode error after the commit.
#[tokio::test]
async fn an_undecodable_member_event_commits_without_its_transition() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!undecodable:localhost");
	let (creator, carol) = (user_id!("@creator:localhost"), user_id!("@carol:localhost"));

	created(services, room, creator, JoinRule::Public, None).await?;

	let state_lock = services.state.mutex.lock(room).await;
	let content = json!({ "membership": 7 });
	let event = pdu_json(event_id!("$undecodable"), room, carol, "m.room.member", &content);
	let event = with_state_key(event, carol.as_str());
	let pdu: PduEvent = from_value(event.clone())?;
	let json: CanonicalJsonObject = from_value(event)?;
	let state = services.state.prepare_local_state(&pdu).await?;
	let appended = services
		.timeline
		.append_local_pdu(&pdu, json, once(pdu.event_id.as_ref()), state, &state_lock)
		.await;

	let installed = services
		.state_accessor
		.room_state_get_id(room, &StateEventType::RoomMember, carol.as_str())
		.await?;

	let cache = &services.state_cache;
	let membership = [
		cache.is_joined(carol, room).await,
		cache.is_invited(carol, room).await,
		cache.is_knocked(carol, room).await,
		cache.is_left(carol, room).await,
	];

	assert!(appended.is_err(), "the decode error returned");
	assert!(
		services
			.timeline
			.get_pdu_id(&pdu.event_id)
			.await
			.is_ok(),
		"the event committed"
	);

	assert_eq!(installed, pdu.event_id, "with the room state it installs");
	assert_eq!(membership, [false; 4], "and no membership row");

	Ok(())
}

/// Creates a v11 `room` that `creator` joined under `rule`, its create naming
/// `predecessor` if given.
///
/// It takes the room's state lock itself, for the three events it appends.
async fn created(
	services: &Services,
	room: &RoomId,
	creator: &UserId,
	rule: JoinRule,
	predecessor: Option<&RoomId>,
) -> Result {
	let _short_id = services
		.short
		.get_or_create_shortroomid(room)
		.await?;

	let state_lock = services.state.mutex.lock(room).await;
	let predecessor = predecessor.map(|room_id| PreviousRoom {
		room_id: room_id.to_owned(),
		event_id: None,
	});

	let create = RoomCreateEventContent {
		room_version: RoomVersionId::V11,
		predecessor,
		..RoomCreateEventContent::new_v11()
	};

	let rules = PduBuilder::state("", &RoomJoinRulesEventContent::new(rule));

	for builder in [
		PduBuilder::state("", &create),
		membership(creator, MembershipState::Join),
		rules,
	] {
		services
			.timeline
			.build_and_append_pdu(builder, creator, room, &state_lock)
			.await?;
	}

	Ok(())
}

fn row<Key>(map: &'static str, key: Key) -> Result<Row>
where
	Key: Serialize + Debug,
{
	Ok((map, serialize_key(key)?.to_vec()))
}

/// A row keyed by the room ID's raw bytes.
///
/// The room's own rows are keyed so, not by a serialized key, and the watcher
/// matches a key's exact bytes.
fn room_row(map: &'static str, room: &RoomId) -> Row { (map, room.as_bytes().to_vec()) }

/// Builds the sent event and appends it with the room state it installs, each
/// row's watcher and one on the event's mapping armed before the append.
///
/// Each row's probe must find the event's mapping at the row's first
/// notification, and every row must have changed by the mapping's first
/// notification: no row is written ahead of the event's write, nor after it.
async fn in_one_write(
	services: &Arc<Services>,
	Sent { builder, sender, room }: Sent<'_>,
	rows: &[Row],
	state_lock: &RoomMutexGuard,
) -> Result {
	let (pdu, json) = services
		.timeline
		.build_pdu(builder, sender, room, state_lock)
		.await?;

	let state = services.state.prepare_local_state(&pdu).await?;
	let (probes, armed) = mapping_probes(services, &pdu.event_id, rows);
	let before = rows
		.iter()
		.map(|(map, key)| ((*map, key.clone()), value(services, map, key)))
		.collect();

	let mapping_probe = Arc::new(MappingProbe {
		services: services.clone(),
		rows: before,
		unchanged: OnceLock::new(),
	});

	let mapped = pin!(services.db["eventid_pduid"].watch_raw_prefix_once(&pdu.event_id));

	arm_watcher(mapped, &mapping_probe);

	services
		.timeline
		.append_local_pdu(&pdu, json, once(pdu.event_id.as_ref()), state, state_lock)
		.await?;

	drop(armed);
	assert_mapped(rows, &probes);
	assert_eq!(
		mapping_probe.unchanged.get(),
		Some(&Vec::new()),
		"every row changed in the event's write"
	);

	Ok(())
}

impl<'a> Sent<'a> {
	/// A member event `sender` sends, naming `target` in `state`.
	fn member(
		room: &'a RoomId,
		sender: &'a UserId,
		target: &'a UserId,
		state: MembershipState,
	) -> Self {
		Self {
			builder: membership(target, state),
			sender,
			room,
		}
	}
}

impl Wake for MappingProbe {
	fn wake(self: Arc<Self>) { self.wake_by_ref(); }

	fn wake_by_ref(self: &Arc<Self>) {
		let unchanged = self
			.rows
			.iter()
			.filter(|((map, key), before)| value(&self.services, map, key) == *before)
			.map(|((map, _), _)| *map)
			.collect();

		self.unchanged.set(unchanged).ok();
	}
}

fn value(services: &Services, map: &str, key: &[u8]) -> Option<Vec<u8>> {
	services.db[map]
		.get_blocking(key)
		.ok()
		.map(|value| value.to_vec())
}
