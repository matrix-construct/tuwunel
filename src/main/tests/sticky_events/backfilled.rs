//! Sticky events the server first receives as older history.
//!
//! Such an event takes a position before the room's newest one, so nothing but
//! the sticky section can carry it to a client that has already synced.

use serde_json::{Value, json};
use tuwunel_core::{
	Result,
	ruma::{EventId, OwnedEventId, RoomId, UserId},
};
use tuwunel_service::{Services, rooms::timeline::Backfilled};

use super::{
	EXTENSION, ONE_EVENT, STICKY_KEY,
	client::{Client, field, register},
	extension_events, extension_request, find,
	forget::forget_delivered_snapshots,
	fresh_copy,
	require::require,
	sign_pdu::sign_pdu,
	sticky_text,
	sync::joined_room,
};

const KATE: &str = "sticky-events-kate-token-000000000";
const LIAM: &str = "sticky-events-liam-token-000000000";

// `{"room":{"timeline":{"limit":1},"state":{"lazy_load_members":true}}}`,
// encoded for a query string.
const LAZY: &str = "%7B%22room%22%3A%7B%22timeline%22%3A%7B%22limit%22%3A1%7D%2C%22state%22%3A%\
                    7B%22lazy_load_members%22%3Atrue%7D%7D%7D";

/// A sticky event met in older history reaches the next sync of an otherwise
/// quiet room once, with its lazily loaded sender.
///
/// Sliding sync offers it once as well and repeats no other state for it, though
/// it knows no snapshot to compare with. It omits rooms the sticky events
/// extension excludes. A user who joins later is offered it too.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn older_history_reaches_the_section(
	services: &Services,
	base: &str,
	alice: &Client<'_>,
	alice_id: &UserId,
) -> Result {
	let kate_id = register(services, "kate", KATE).await?;

	register(services, "liam", LIAM).await?;

	let kate = Client { services, base, token: KATE };
	let liam = Client { services, base, token: LIAM };
	let room = &alice
		.create_room(&json!({ "preset": "public_chat" }))
		.await?;

	let room_key = room.as_str();

	kate.act(room, "join").await?;
	alice.send_text(room, "quiet", "quiet").await?;

	let sync = alice
		.get(&format!("sync?timeout=0&filter={LAZY}"))
		.await?;

	let since = field(&sync, "next_batch")?;
	let member = "m.room.member";
	let extension = extension_request(&json!([[member, "$LAZY"], [member, "$ME"]]));

	let sliding = alice.sliding_sync(None, 0, &extension).await?;
	let pos = field(&sliding, "pos")?;

	require(
		member_among(&sliding["rooms"][room_key]["required_state"], alice_id).is_some(),
		"the first sliding sync lacked the user's own membership",
	)?;

	require(
		member_of(&sync["rooms"]["join"][room_key], &kate_id).is_none(),
		"the first sync already carried the sender's membership",
	)?;

	let excluding = json!({
		"conn_id": "excluding",
		"lists": extension["lists"],
		"extensions": { EXTENSION: { "enabled": true, "lists": [], "rooms": [] } },
	});

	let excluded = alice.sliding_sync(None, 0, &excluding).await?;
	let sticky = backfill(services, &kate_id, room).await?;
	let since = offered_with_its_sender(alice, room, since, &sticky, &kate_id).await?;
	let sync = lazy_sync(alice, &since).await?;

	require(
		find(&sync["rooms"]["join"][room_key][STICKY_KEY]["events"], &sticky).is_none(),
		"the section repeated an event it had offered",
	)?;

	let excluded = alice
		.sliding_sync(Some(field(&excluded, "pos")?), 0, &excluding)
		.await?;

	require(
		excluded["rooms"].get(room_key).is_none(),
		"a room outside the extension's selection was sent for its sticky event",
	)?;

	forget_delivered_snapshots(services).await?;

	let sliding = alice
		.sliding_sync(Some(pos), 0, &extension)
		.await?;

	let members = &sliding["rooms"][room_key]["required_state"];

	require(
		find(extension_events(&sliding, room), &sticky).is_some_and(fresh_copy),
		"the extension omitted an event from older history in a quiet room",
	)?;

	require(
		member_among(members, &kate_id).is_some(),
		"the extension's event came without its sender's membership",
	)?;

	require(
		member_among(members, alice_id).is_none(),
		"the extension's event repeated state the client held",
	)?;

	alice
		.send_text(room, "stirred", "stirred")
		.await?;

	let sliding = alice
		.sliding_sync(Some(field(&sliding, "pos")?), 0, &extension)
		.await?;

	require(
		find(extension_events(&sliding, room), &sticky).is_none(),
		"the extension repeated an event it had offered",
	)?;

	liam.act(room, "join").await?;

	let sync = liam
		.get(&format!("sync?timeout=0&filter={ONE_EVENT}"))
		.await?;

	require(
		find(&joined_room(&sync, room)?[STICKY_KEY]["events"], &sticky).is_some_and(fresh_copy),
		"a later joiner was not offered an event from older history",
	)
}

fn member_of<'a>(joined: &'a Value, user_id: &UserId) -> Option<&'a Value> {
	member_among(&joined["state"]["events"], user_id)
}

fn member_among<'a>(events: &'a Value, user_id: &UserId) -> Option<&'a Value> {
	events
		.as_array()?
		.iter()
		.find(|event| event["type"] == "m.room.member" && event["state_key"] == user_id.as_str())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn backfill(services: &Services, sender: &UserId, room: &RoomId) -> Result<OwnedEventId> {
	let (event_id, pdu) = sign_pdu(services, sender, room, sticky_text("backfilled")?).await?;
	let origin = services.globals.server_name();
	let stored = services
		.timeline
		.backfill_pdu(room, origin, pdu)
		.await?;

	require(stored == Backfilled::Prepended, "the event did not join the room's history")?;

	Ok(event_id)
}

/// The next sync after `since` offers the event in the section alone, beside
/// its sender's membership.
///
/// Returns that sync's token, from which the event must not come again.
#[tracing::instrument(level = "debug", skip_all)]
async fn offered_with_its_sender(
	client: &Client<'_>,
	room: &RoomId,
	since: &str,
	sticky: &EventId,
	sender: &UserId,
) -> Result<String> {
	let sync = lazy_sync(client, since).await?;

	let joined = joined_room(&sync, room)?;

	require(
		find(&joined[STICKY_KEY]["events"], sticky).is_some_and(fresh_copy),
		"the section omitted an event from older history",
	)?;

	require(
		find(&joined["timeline"]["events"], sticky).is_none(),
		"the timeline carried an event from older history",
	)?;

	require(
		member_of(joined, sender).is_some(),
		"the section came without its sender's membership",
	)?;

	field(&sync, "next_batch").map(ToOwned::to_owned)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn lazy_sync(client: &Client<'_>, since: &str) -> Result<Value> {
	client
		.get(&format!("sync?timeout=0&since={since}&filter={LAZY}"))
		.await
}
