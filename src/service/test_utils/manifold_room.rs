//! Builds a room with three states stored as versions, one of them a side version.
//!
//! A read of a state is compared with the cells listed here.

#[cfg(test)]
mod tests;

use ruma::{
	EventId, OwnedEventId, OwnedRoomId, RoomId, event_id, events::StateEventType, room_id,
	user_id,
};
use serde_json::{Value as JsonValue, from_value, json};
use tuwunel_core::{Result, config::Figment, implement};
use tuwunel_database::serialize_key;
use tuwunel_matrix::{EventTypeExt, TypeStateKey};

use super::{Fixture, alice, fixture, pdu_json, set_room_state, store_state_event};
use crate::{
	Services,
	rooms::{
		manifold::{
			key::{MainKey, Position},
			tests::{
				oracle::{Edit, Oracle},
				rows::store,
			},
		},
		short::{ShortEventId, ShortStateHash},
	},
};

/// A room and the handles of its states.
///
/// Its pointer names the second of them.
pub(crate) struct Room {
	pub(crate) room_id: OwnedRoomId,

	/// The states: two on the chain, then a side version over the first.
	pub(crate) versions: [ShortStateHash; 3],

	/// A stored message whose event row names the first state.
	pub(crate) message: OwnedEventId,

	/// Bob's stored leave, which the second state holds.
	pub(crate) departure: OwnedEventId,
}

/// A cell of the room by its type and state key, with the event each state holds
/// there.
///
/// The events follow the order of [`Room::versions`], `None` where that state
/// lacks the cell.
type Cell = (StateEventType, &'static str, [Option<&'static EventId>; 3]);

type Stored = (TypeStateKey, ShortEventId);

// Far above any count a test store reaches, so none is another state's handle.
const POSITIONS: [ShortStateHash; 3] = [1 << 41, (1 << 41) + 2, (1 << 41) + 4];

const MEMBER: &str = "m.room.member";
const TOPIC: &str = "m.room.topic";
const VISIBILITY: &str = "m.room.history_visibility";

// Its shorter key comes last in a version, where `Ord` puts it first.
const CUSTOM: &str = "org.example.cell";

/// Builds a fixture that holds the manifold room.
///
/// `None` where `fixture` answers it, in a test's parent process.
pub(crate) async fn manifold_fixture() -> Result<Option<(Fixture, Room)>> {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(None);
	};

	let seeded = manifold_room(&fixture.services).await?;

	Ok(Some((fixture, seeded)))
}

/// Builds the room `!seeded:localhost`.
///
/// The second state follows the first on the chain: it changes the topic and
/// Bob's membership, adds a name and removes a cell. The third branches from the
/// first, with a visibility and a topic of its own, Carol's join and another
/// cell removed.
pub(crate) async fn manifold_room(services: &Services) -> Result<Room> {
	let room_id = room_id!("!seeded:localhost");
	let (message, departure) = (event_id!("$message"), event_id!("$bob_leave"));

	services
		.short
		.get_or_create_shortroomid(room_id)
		.await?;

	let put = async |event_id, cell, content: JsonValue| {
		stored(services, room_id, event_id, cell, &content).await
	};

	let member = |membership: &str| json!({ "membership": membership });
	let topic = |topic: &str| json!({ "topic": topic });
	let (version, joined) =
		(json!({ "room_version": "11" }), json!({ "history_visibility": "joined" }));

	let create = put(event_id!("$create"), ("m.room.create", ""), version).await?;
	let alice = put(event_id!("$alice"), (MEMBER, "@alice:localhost"), member("join")).await?;
	let bob = put(event_id!("$bob"), (MEMBER, "@bob:localhost"), member("join")).await?;
	let visibility = put(event_id!("$visibility"), (VISIBILITY, ""), joined).await?;
	let topic_a = put(event_id!("$topic_a"), (TOPIC, ""), topic("a")).await?;
	let short = put(event_id!("$short"), (CUSTOM, "a"), json!({})).await?;
	let long = put(event_id!("$long"), (CUSTOM, "aa"), json!({})).await?;
	let topic_b = put(event_id!("$topic_b"), (TOPIC, ""), topic("b")).await?;
	let bob_leave = put(departure, (MEMBER, "@bob:localhost"), member("leave")).await?;
	let name =
		put(event_id!("$name"), ("m.room.name", ""), json!({ "name": "Versions" })).await?;

	let carol = put(event_id!("$carol"), (MEMBER, "@carol:localhost"), member("join")).await?;
	let invited = json!({ "history_visibility": "invited" });
	let visibility_c = put(event_id!("$visibility_c"), (VISIBILITY, ""), invited).await?;
	let topic_c = put(event_id!("$topic_c"), (TOPIC, ""), topic("c")).await?;

	let first = [&create, &alice, &bob, &visibility, &topic_a, &short, &long];
	let edits: [&[Edit]; 3] = [
		&first.map(set),
		&[unset(&long), set(&topic_b), set(&bob_leave), set(&name)],
		&[unset(&short), set(&visibility_c), set(&topic_c), set(&carol)],
	];

	store(&services.manifold, &versions(room_id, edits))?;
	store_message(services, room_id, message, POSITIONS[0]).await?;
	set_room_state(services, room_id, POSITIONS[1]).await;

	Ok(Room {
		room_id: room_id.to_owned(),
		versions: POSITIONS,
		message: message.to_owned(),
		departure: departure.to_owned(),
	})
}

/// Deletes a cell's row at one of the room's chain versions.
///
/// A read of that version's own rows then gives the cell's earlier event, or
/// none, where the room's current state still gives the event itself.
#[implement(Room)]
pub(crate) fn drop_chain_row(
	&self,
	services: &Services,
	index: usize,
	(event_type, state_key): (&str, &str),
) -> Result {
	let position = Position(self.versions[index]);
	let key: MainKey<'_> = (&self.room_id, event_type, state_key, position);

	services.db["roomcellposition_shorteventid"].remove(&serialize_key(key)?);

	Ok(())
}

/// Records the room's first version as the state before each event.
///
/// Returns the version's handle.
#[implement(Room)]
pub(crate) fn record_first(
	&self,
	services: &Services,
	events: [ShortEventId; 2],
) -> ShortStateHash {
	let first = self.versions[0];

	for shorteventid in events {
		services
			.state
			.put_event_state((shorteventid, first));
	}

	first
}

/// Lists the cells one of the room's states holds.
///
/// The index is the state's in [`Room::versions`]. A cell the state lacks is
/// left out, and the rest come in the order of [`manifold_cells`].
pub(crate) fn manifold_state(index: usize) -> impl Iterator<Item = (TypeStateKey, OwnedEventId)> {
	manifold_cells()
		.into_iter()
		.filter_map(move |(kind, state_key, held)| {
			let event_id = held[index]?.to_owned();

			Some((kind.with_state_key(state_key), event_id))
		})
}

/// Lists every cell the room's states set, and a last one none of them sets.
///
/// The list is written out apart from the edits that store the states, so a read
/// is not compared with what it read.
pub(crate) fn manifold_cells() -> [Cell; 10] {
	let [create, alice] = [event_id!("$create"), event_id!("$alice")].map(Some);
	let [bob, bob_leave] = [event_id!("$bob"), event_id!("$bob_leave")].map(Some);
	let [joined, invited] = [event_id!("$visibility"), event_id!("$visibility_c")].map(Some);
	let topics = [event_id!("$topic_a"), event_id!("$topic_b"), event_id!("$topic_c")];
	let [carol, name] = [event_id!("$carol"), event_id!("$name")].map(Some);
	let [short, long] = [event_id!("$short"), event_id!("$long")].map(Some);

	[
		("m.room.create".into(), "", [create; 3]),
		(MEMBER.into(), "@alice:localhost", [alice; 3]),
		(MEMBER.into(), "@bob:localhost", [bob, bob_leave, bob]),
		(MEMBER.into(), "@carol:localhost", [None, None, carol]),
		(VISIBILITY.into(), "", [joined, joined, invited]),
		(TOPIC.into(), "", topics.map(Some)),
		("m.room.name".into(), "", [None, name, None]),
		(CUSTOM.into(), "a", [short, short, None]),
		(CUSTOM.into(), "aa", [long, None, long]),
		("m.room.tombstone".into(), "", [None; 3]),
	]
}

async fn stored(
	services: &Services,
	room_id: &RoomId,
	event_id: &EventId,
	(event_type, state_key): (&str, &str),
	content: &JsonValue,
) -> Result<Stored> {
	let cell = (&event_type.into(), state_key);
	let (cell, _) =
		store_state_event(services, room_id, event_id, alice(), cell, content).await?;

	let shorteventid = services.short.get_shorteventid(event_id).await?;

	Ok((cell, shorteventid))
}

/// Stores a message whose event row names a state.
///
/// The row is written alone, so the message is no part of the room's timeline.
async fn store_message(
	services: &Services,
	room_id: &RoomId,
	event_id: &EventId,
	shortstatehash: ShortStateHash,
) -> Result {
	let content = json!({ "msgtype": "m.text", "body": "before the changes" });
	let sender = user_id!("@alice:localhost");
	let pdu = from_value(pdu_json(event_id, room_id, sender, "m.room.message", &content))?;

	services.timeline.add_pdu_outlier(event_id, &pdu);

	let shorteventid = services
		.short
		.get_or_create_shorteventid(event_id)
		.await?;

	services
		.state
		.put_event_state((shorteventid, shortstatehash));

	Ok(())
}

// The third version branches from the first, so its group is laid over a state
// the chain has since left.
fn versions(room_id: &RoomId, [first, second, third]: [&[Edit]; 3]) -> Oracle {
	let mut oracle = Oracle::new(room_id);

	oracle.chain(POSITIONS[0], first);
	oracle.chain(POSITIONS[1], second);
	oracle.side(POSITIONS[2], POSITIONS[0], third);
	oracle
}

fn set((cell, shorteventid): &Stored) -> Edit { (cell.clone(), Some(*shorteventid)) }

fn unset((cell, _): &Stored) -> Edit { (cell.clone(), None) }
