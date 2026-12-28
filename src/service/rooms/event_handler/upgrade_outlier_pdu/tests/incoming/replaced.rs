//! A backfilled membership change names the membership it replaced.
//!
//! Backfill computes no state, so the replaced membership comes from the
//! change's own authorization events, which this server already holds. Bob
//! created the room; Carol's changes are older than what the room holds.

use ruma::{OwnedEventId, RoomId, RoomVersionId, room_id};
use serde_json::{Value as JsonValue, from_value, json};
use tuwunel_core::{Result, config::Figment};
use tuwunel_database::serialize_key;
use tuwunel_matrix::{PduEvent, room_version::rules as room_version_rules};

use super::{
	MemberEvent, SignedEvent, backfill, bob, carol, created, member, member_event, redaction,
	remote, stored,
};
use crate::{
	Services,
	rooms::timeline::Backfilled,
	test_utils::{fixture, remote_key, remote_signed, timeline_room, with_field},
};

/// A room this server holds from its opening, before Carol's changes.
///
/// Later events cite her join and rename as authorization events. Both remain
/// outliers and can still be backfilled.
struct Renamed {
	/// The room's create event and Bob's join, which authorize what Bob sends.
	creator_auth: [OwnedEventId; 2],

	/// Carol's join, under the name "Carol".
	joined: SignedEvent,

	/// Carol's change of her name to "Caro".
	renamed: SignedEvent,
}

/// Carol's rename names her join, Bob's kick of her names the rename, and her
/// join, which replaced nothing, names no event.
///
/// The kick also cites Bob's join, ahead of Carol's rename.
#[tokio::test]
async fn a_backfilled_membership_change_names_what_it_replaced() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!renamed:remote.example");
	let Renamed {
		creator_auth: [create, creator_join],
		joined,
		renamed,
	} = renamed_room(services, room).await?;

	let kick = member_event(MemberEvent {
		room,
		sender: bob(),
		target: carol(),
		membership: "leave",
		prev: &renamed.0,
		auth: &[&create, &creator_join, &renamed.0],
		depth: 6,
		ts: 6,
	});

	let kick = signed(services, kick)?;
	let ids = [&kick, &renamed, &joined].map(|(id, _)| id.clone());

	for event in [kick, renamed, joined] {
		prepend(services, room, event).await?;
	}

	let [kick_id, renamed_id, joined_id] = &ids;
	let kick = stored(services, kick_id).await?;
	let renamed = stored(services, renamed_id).await?;
	let joined = stored(services, joined_id).await?;

	let unsigned = |name: &str, replaced: &OwnedEventId| {
		json!({
			"prev_content": { "membership": "join", "displayname": name },
			"prev_sender": carol(),
			"replaces_state": replaced,
		})
	};

	assert_eq!(
		renamed["unsigned"],
		unsigned("Carol", joined_id),
		"the rename replaced the join"
	);
	assert_eq!(kick["unsigned"], unsigned("Caro", renamed_id), "the kick replaced the rename");
	assert!(joined.get("unsigned").is_none(), "the join replaced nothing");

	Ok(())
}

/// The rename copies Carol's join without her earlier name, which Bob's
/// redaction of the join removes.
///
/// The redaction still waits for the join to be placed, so the stored join
/// shows the name when the rename is backfilled.
#[tokio::test]
async fn a_backfilled_change_copies_no_redacted_profile() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!copied:remote.example");
	let (joined_id, renamed) =
		redacted_then_renamed(services, room, |room| &room.joined.0).await?;

	assert_eq!(
		renamed["unsigned"]["prev_content"],
		json!({ "membership": "join" }),
		"the join as redacted"
	);

	assert_eq!(renamed["unsigned"]["replaces_state"], json!(joined_id), "which it still names");
	assert_eq!(renamed["content"]["displayname"], "Caro", "keeping its own name");

	Ok(())
}

/// A redaction of the rename itself, backfilled first, drops what the rename
/// would name.
///
/// Redaction strips the same fields from an event already in the timeline.
#[tokio::test]
async fn a_backfilled_change_placed_redacted_names_nothing() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!dropped:remote.example");
	let (_, renamed) = redacted_then_renamed(services, room, |room| &room.renamed.0).await?;
	let unsigned = &renamed["unsigned"];

	assert!(unsigned["redacted_because"].is_object(), "the rename is placed redacted");
	assert!(unsigned.get("prev_content").is_none(), "without the content it replaced");
	assert!(unsigned.get("replaces_state").is_none(), "or the event");

	Ok(())
}

/// When a redaction pending for Carol's join cannot be read, the rename is
/// placed without the join's content.
///
/// One pending row does not decode, and another names a redaction this server
/// lacks. Whether either redacts the join is unknown, so an unredacted copy
/// could show a redacted name.
#[tokio::test]
async fn an_unreadable_pending_redaction_leaves_the_replaced_content_out() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let cases = [
		(room_id!("!malformed:remote.example"), "no event ID"),
		(room_id!("!absent:remote.example"), "$absent"),
	];

	for (room, reason) in cases {
		let Renamed { joined, renamed, .. } = renamed_room(services, room).await?;
		let renamed_id = renamed.0.clone();
		let row = serialize_key((room, &joined.0, reason))?;

		services.db["pendingredactions"].insert(&row, []);

		prepend(services, room, renamed).await?;

		let renamed = stored(services, &renamed_id).await?;

		assert_eq!(renamed["content"]["displayname"], "Caro", "{reason}: the rename is placed");
		assert!(renamed.get("unsigned").is_none(), "{reason}: naming nothing");
	}

	Ok(())
}

/// Backfills Bob's redaction of the event `target` picks, then Carol's rename,
/// and returns the redacted event's ID with the rename's stored row.
///
/// History arrives newest first, so the redaction comes before its target.
#[tracing::instrument(level = "debug", skip_all)]
async fn redacted_then_renamed(
	services: &Services,
	room: &RoomId,
	target: fn(&Renamed) -> &OwnedEventId,
) -> Result<(OwnedEventId, JsonValue)> {
	let events = renamed_room(services, room).await?;
	let target = target(&events).clone();
	let Renamed { creator_auth, renamed, .. } = events;
	let auth = creator_auth.each_ref();
	let redacted = redaction(room, bob(), &target, &renamed.0, &auth, (6, 6));
	let redacted = signed(services, redacted)?;
	let renamed_id = renamed.0.clone();

	for event in [redacted, renamed] {
		prepend(services, room, event).await?;
	}

	let renamed = stored(services, &renamed_id).await?;

	Ok((target, renamed))
}

#[tracing::instrument(level = "debug", skip_all)]
async fn renamed_room(services: &Services, room: &RoomId) -> Result<Renamed> {
	let sign = |event| signed(services, event);
	let [create, creator_join, public] = created(&sign, room)?;
	let creator_auth = [create.0.clone(), creator_join.0.clone()];
	let named = |event, name| {
		with_field(event, "content", json!({ "membership": "join", "displayname": name }))
	};

	let join = member(room, carol(), &public.0, &[&create.0, &public.0], (4, 4));
	let joined = sign(named(join, "Carol"))?;
	let auth = [&create.0, &public.0, &joined.0];
	let rename = member(room, carol(), &joined.0, &auth, (5, 5));
	let renamed = sign(named(rename, "Caro"))?;

	timeline_room(services, room, [create, creator_join, public]).await?;

	for event in [&joined, &renamed] {
		hold(services, room, event).await?;
	}

	Ok(Renamed { creator_auth, joined, renamed })
}

fn signed(services: &Services, event: JsonValue) -> Result<SignedEvent> {
	let origin = remote();
	let key = remote_key(services, origin)?;

	remote_signed(origin, &key, &RoomVersionId::V11, event)
}

/// Stores an event as an outlier.
///
/// Fetching an event another cites as authorization leaves it stored this way:
/// known, and outside the timeline.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn hold(
	services: &Services,
	room: &RoomId,
	(id, event): &SignedEvent,
) -> Result {
	let rules = room_version_rules(&RoomVersionId::V11)?;
	let event = from_value(event.clone())?;
	let (_, event) = PduEvent::from_object_federation(room, id, event, &rules)?;

	services
		.timeline
		.add_outlier_unless_accepted(id, &event)
		.await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn prepend(services: &Services, room: &RoomId, event: SignedEvent) -> Result {
	let backfilled = backfill(services, room, event).await?;

	assert!(matches!(backfilled, Backfilled::Prepended), "the event is prepended");

	Ok(())
}
