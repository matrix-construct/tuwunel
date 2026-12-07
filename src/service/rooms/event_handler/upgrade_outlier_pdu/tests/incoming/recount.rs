//! A member event accepted with a replay commits the room's counts over the
//! replay's rows in its write, and drops the room's cached appservice answers:
//! through its own member transition, or through the replay when it has none.
//!
//! The room's invite-only rules carry an earlier timestamp than its public
//! ones, so resolving Bob's profile change on a bridged user's branch keeps the
//! public rules and replays that user's soft-failed join.

use std::sync::Arc;

use futures::FutureExt;
use ruma::{RoomId, RoomVersionId, api::error::ErrorKind, room_id, user_id};
use serde_json::{Value as JsonValue, json};
use tuwunel_core::{Error, Result, config::Figment, utils::BoolExt};
use tuwunel_database::{keyval::KeyBuf, serialize_key};

use super::{bob, join_rules, member, opened, remote};
use crate::{
	Services,
	test_utils::{
		aggregate_count, bridge, fixture, one_write, readable, receive, remote_create,
		remote_key, remote_signed, signed, timeline_room, with_field,
	},
};

#[tokio::test]
async fn a_member_event_recounts_over_its_replay() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let room = room_id!("!recount:remote.example");
	let content = json!({ "membership": "join" });

	replayed(&fixture.services, room, content, true).await
}

#[tokio::test]
async fn an_undecodable_member_event_leaves_the_recount_to_its_replay() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let room = room_id!("!undecodable:remote.example");
	let content = json!({ "membership": "join", "is_direct": 7 });

	replayed(&fixture.services, room, content, false).await
}

/// Receives Bob's profile change carrying `content` on the bridged user's
/// branch, whose receipt returns the content's decode error unless `decodes`.
///
/// The event's row, the replayed join and the room's count of two must first
/// appear in one write, and the bridge's answer for the room, cached as no
/// member before, must read yes after.
async fn replayed(
	services: &Arc<Services>,
	room: &'static RoomId,
	content: JsonValue,
	decodes: bool,
) -> Result {
	let origin = remote();
	let (bridged, appservice) = (user_id!("@bridged_a:localhost"), bridge()?);
	let key = remote_key(services, origin)?;
	let sign = |event| remote_signed(origin, &key, &RoomVersionId::V11, event);
	let create = sign(remote_create(room, bob()))?;
	let create_id = create.0.clone();
	let [creator_join, public] = opened(&sign, room, &create_id)?;
	let creator_auth = [&create_id, &creator_join.0];
	let invite = sign(join_rules(room, "invite", &public.0, creator_auth, (4, 1)))?;
	let join = member(room, bridged, &public.0, &[&create_id, &public.0], (4, 11));
	let join = signed(services, &RoomVersionId::V11, join)?;
	let join_id = join.0.clone();
	let profile_auth = [&create_id, &creator_join.0, &public.0];
	let profile = member(room, bob(), &join_id, &profile_auth, (5, 30));
	let profile = sign(with_field(profile, "content", content))?;
	let profile_id = profile.0.clone();

	timeline_room(services, room, [create, creator_join, public, invite]).await?;
	receive(services, origin, room, join).await?;

	let soft_failed = services
		.pdu_metadata
		.is_event_soft_failed(&join_id)
		.await?;

	let cache = &services.state_cache;
	let cached = cache.appservice_in_room(room, &appservice).await;

	assert!(soft_failed, "the bridged user's join is soft-failed");
	assert!(cached.is_false(), "a bridged member already");

	let rows = [
		("eventid_pduid", KeyBuf::from_slice(profile_id.as_bytes())),
		("roomuserid_joined", serialize_key((room, bridged))?),
		("roomid_joinedcount", KeyBuf::from_slice(room.as_bytes())),
	];

	let received = receive(services, origin, room, profile).map(|received| {
		let decoded = match received {
			| Ok(_) => true,
			| Err(Error::Request(ErrorKind::BadJson, ..)) => false,
			| Err(error) => return Err(error),
		};

		assert_eq!(decoded, decodes, "the member's decode error returned");
		Ok(())
	});

	let seen = one_write(services, &rows, received, move |services| {
		services.db["eventid_pduid"]
			.get_blocking(profile_id.as_bytes())
			.is_ok()
			&& readable(services, "roomuserid_joined", (room, bridged))
			&& aggregate_count(services, "roomid_joinedcount", room) == Some(2)
	})
	.await?;

	assert_eq!(seen, [Some(true); 3], "a row of the event's counts outside its write");
	assert!(cache.appservice_in_room(room, &appservice).await, "the cached answer kept");

	Ok(())
}
