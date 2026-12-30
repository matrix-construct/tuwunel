mod aggregate;
mod join_end;
mod membership;

use std::{pin::pin, time::Duration};

use futures::StreamExt;
use minicbor_serde::tag::Required;
use ruma::{
	OwnedRoomId, OwnedServerName, ServerName, event_id, events::room::member::MembershipState,
	room_id, serde::Raw, server_name, user_id,
};
use serde_json::{Value as JsonValue, json};
use tuwunel_core::{
	Result,
	config::Figment,
	utils::{future::pending_after, stream::IterStream},
};
use tuwunel_database::{Cbor, Json, serialize_val};
use tuwunel_matrix::PduCount;

use super::{FORGOTTEN_STATE, MembershipUpdate, StrippedState, invite_sender};
use crate::test_utils::{
	bridge, fixture, invite, json_events, membership, membership_update, set_membership,
};

/// How long a test lets an append run before it counts it as waiting for the
/// lock the test holds.
const PARKED: Duration = Duration::from_millis(500);

#[test]
fn forgotten_state_is_cbor_tag_ten_enclosing_null() -> Result {
	let encoded = serialize_val(Cbor(Required::<10, Option<()>>::new(None)))?;

	assert_eq!(encoded.as_slice(), FORGOTTEN_STATE);

	Ok(())
}

#[tokio::test]
async fn forgotten_state_requires_the_exact_marker() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let user = user_id!("@alice:localhost");
	let room = room_id!("!forgotten:localhost");
	let cache = &services.state_cache;

	let config = &services.server.config.rooms;

	assert!(config.prune_require_forgotten);
	services.db["roomuserid_leftcount"].put((room, user), 1_u64);

	for state in [FORGOTTEN_STATE, b"\xCA\xF6\0", b"\xCA\xF6\xFF", b"null", b"[]"] {
		services.db["userroomid_leftstate"].put_raw((user, room), state);
		let forgotten = state == FORGOTTEN_STATE;

		assert_eq!(cache.can_prune_room(room, true).await?, forgotten);
		assert!(cache.can_prune_room(room, false).await?);
		assert_eq!(cache.is_forgotten(user, room).await?, forgotten);
		assert_eq!(cache.is_left(user, room).await, !forgotten);
		assert_eq!(cache.rooms_left(user).count().await, usize::from(!forgotten));
		assert_eq!(cache.rooms_departed(user).count().await, 1);
	}

	services.db["roomuserid_knockedcount"].put((room, user), 2_u64);
	assert!(!cache.can_prune_room(room, true).await?);
	assert!(!cache.can_prune_room(room, false).await?);
	services.db["roomuserid_knockedcount"].del((room, user));

	services.db["roomuserid_leftcount"].del((room, user));
	cache.forget(room, user).await?;
	cache.forget(room, user).await?;
	assert_eq!(cache.rooms_departed(user).count().await, 0);
	assert!(!cache.is_left(user, room).await);
	assert!(!cache.is_forgotten(user, room).await?);

	Ok(())
}

/// A user's room lists hold only the rows keyed by that exact user ID, not
/// those of a user whose server name extends hers.
#[tokio::test]
async fn room_lists_stop_at_the_user_id_boundary() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let alice = user_id!("@alice:example.test");
	let neighbor = user_id!("@alice:example.test.extra");
	let own = room_id!("!own:example.test");
	let other = room_id!("!other:example.test.extra");

	for map in [
		"userroomid_joined",
		"userroomid_invitestate",
		"userroomid_knockedstate",
		"userroomid_leftstate",
	] {
		services.db[map].put_raw((alice, own), b"");
		services.db[map].put_raw((neighbor, other), b"");
	}

	let state_cache = &services.state_cache;
	// heterogeneous stream array
	let lists = [
		state_cache.rooms_joined(alice).boxed(),
		state_cache.rooms_invited(alice).boxed(),
		state_cache.rooms_knocked(alice).boxed(),
		state_cache.rooms_left(alice).boxed(),
	];

	for rooms in lists {
		let rooms: Vec<OwnedRoomId> = rooms.map(ToOwned::to_owned).collect().await;

		assert_eq!(rooms, [own.to_owned()]);
	}

	Ok(())
}

#[tokio::test]
async fn once_joined_users_are_found_by_room() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!room:localhost");
	let stayed = user_id!("@alice:localhost");
	let left = user_id!("@bob:localhost");
	let elsewhere = user_id!("@carol:localhost");

	for (room, user) in [(room, stayed), (room, left), (room_id!("!other:localhost"), elsewhere)]
	{
		set_membership(services, room, user, MembershipState::Join).await?;
	}

	set_membership(services, room, left, MembershipState::Leave).await?;

	let joined: Vec<_> = services
		.state_cache
		.room_useroncejoined(room)
		.map(ToOwned::to_owned)
		.collect()
		.await;

	assert_eq!(joined, [stayed, left]);

	Ok(())
}

/// Invites name the servers to answer them through, the newest invite's first.
///
/// Each server is named once, ten at most. A row an older version wrote, sorted
/// by name, is read whole.
#[tokio::test]
async fn invites_keep_every_server_they_name() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let cache = &services.state_cache;
	let room = room_id!("!many:example.test");
	let named = |names: &[&str]| -> Vec<OwnedServerName> {
		names
			.iter()
			.map(|name| ServerName::parse(name).expect("a server name"))
			.collect()
	};

	services.db["roomid_inviteviaservers"]
		.insert(room.as_bytes(), b"a.example\xFFm.example\xFFz.example");

	let holds = async |expected: Vec<OwnedServerName>| {
		let stored: Vec<_> = cache.servers_invite_via(room).collect().await;

		assert_eq!(stored, expected);
	};

	holds(named(&["a.example", "m.example", "z.example"])).await;

	let numbers = 0..9;
	let many: Vec<_> = numbers.map(|n| format!("n{n}.example")).collect();
	let many: Vec<_> = many.iter().map(String::as_str).collect();
	let invites = [
		(user_id!("@alice:localhost"), named(&["y.example", "m.example", "b.example"])),
		(user_id!("@bob:localhost"), named(&many)),
	];

	let expected = [
		named(&["y.example", "m.example", "b.example", "a.example", "z.example"]),
		named(&[many.as_slice(), &["y.example"]].concat()),
	];

	let counts = 1..;

	for ((count, (user, via)), expected) in counts.zip(invites).zip(expected) {
		cache
			.update_membership(MembershipUpdate {
				invite_via: Some(via),
				update_joined_count: false,
				..membership_update(room, user, MembershipState::Invite, count)
			})
			.await?;

		holds(expected).await;
	}

	Ok(())
}

/// A room's invite routing hints come from the row keyed by that exact room ID,
/// not from a room whose server name extends it.
///
/// An empty row yields no hint rather than a panic.
#[tokio::test]
async fn invite_routing_hints_stop_at_the_room_id_boundary() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let cache = &services.state_cache;
	let alice = user_id!("@alice:localhost");
	let own = room_id!("!own:example.test");
	let bare = room_id!("!bare:example.test");
	let invites = [
		(room_id!("!own:example.test.extra"), server_name!("z.example")),
		(own, server_name!("a.example")),
		(room_id!("!bare:example.test.extra"), server_name!("y.example")),
	];

	for (count, (room, via)) in (1..).zip(invites) {
		cache
			.update_membership(MembershipUpdate {
				invite_via: Some([via.to_owned()].into()),
				update_joined_count: false,
				..membership_update(room, alice, MembershipState::Invite, count)
			})
			.await?;
	}

	let servers: Vec<_> = cache.servers_invite_via(own).collect().await;

	assert_eq!(servers, [server_name!("a.example").to_owned()]);
	assert_eq!(cache.servers_invite_via(bare).count().await, 0, "read a longer room's hints");

	services.db["roomid_inviteviaservers"].insert(bare.as_bytes(), b"");
	assert_eq!(cache.servers_invite_via(bare).count().await, 0, "an empty row yielded a server");

	Ok(())
}

/// A replayed knock carrying no stripped state keeps the summary stored with
/// the knock.
///
/// A remote join by another local user replays the knock with no stripped
/// state. A replay carrying an empty list keeps the stored summary too.
#[tokio::test]
async fn a_replayed_knock_keeps_its_stored_summary() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let state_cache = &fixture.services.state_cache;
	let alice = user_id!("@alice:localhost");
	let room_id = room_id!("!knock:example.test");
	let name_event = json!({
		"type": "m.room.name", "state_key": "", "sender": "@bob:example.test",
		"content": {"name": "Knock"},
	});

	let summary = vec![Raw::new(&name_event)?.cast_unchecked()];
	let knock = |count, last_state| MembershipUpdate {
		last_state,
		update_joined_count: false,
		..membership_update(room_id, alice, MembershipState::Knock, count)
	};

	state_cache
		.update_membership(knock(1, Some(summary)))
		.await?;

	for replay in [knock(2, None), knock(3, Some(Vec::new()))] {
		state_cache.update_membership(replay).await?;
	}

	let stored = state_cache.knock_state(alice, room_id).await?;

	assert_eq!(stored.len(), 1, "the stored summary survives the replays");

	let stored_event: JsonValue = stored[0].deserialize_as_unchecked()?;

	assert_eq!(stored_event, name_event);

	Ok(())
}

#[tokio::test]
async fn invite_event_follows_the_count_row() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let cache = &services.state_cache;
	let room = room_id!("!invite-tail:example.test");
	let user = user_id!("@alice:localhost");
	let first = event_id!("$first");
	let second = event_id!("$second");

	for (count, invite_event) in [(1, Some(first)), (2, Some(second)), (3, None)] {
		cache
			.update_membership(MembershipUpdate {
				invite_event,
				last_state: Some(Vec::new()),
				update_joined_count: false,
				..membership_update(room, user, MembershipState::Invite, count)
			})
			.await?;

		assert_eq!(cache.get_invite_count(room, user).await?, count);
		let stored = cache.get_invite_event(room, user).await?;

		assert_eq!(
			stored.as_deref(),
			invite_event,
			"re-invite did not replace or clear its event ID"
		);
	}

	for tail in [
		b"\x00\x00\x00\x00\x00\x00\x00\x03\xff\xffjunk".as_slice(),
		b"\x00\x00\x00\x00\x00\x00\x00\x03$i",
		b"\x00\x00\x00\x00\x00\x00\x00\x03\xff$i\xffjunk",
	] {
		services.db["roomuserid_invitecount"].put_raw((room, user), tail);
		assert!(cache.get_invite_event(room, user).await.is_err(), "bad framing accepted");
	}

	cache
		.update_membership(MembershipUpdate {
			invite_event: Some(first),
			update_joined_count: false,
			..membership_update(room, user, MembershipState::Invite, 4)
		})
		.await?;

	cache
		.update_membership(membership_update(room, user, MembershipState::Leave, 5))
		.await?;

	assert!(cache.get_invite_event(room, user).await.is_err(), "leave kept the invite ID");

	Ok(())
}

/// A knock summary is read with only the last of the user's own member events.
///
/// An earlier version stored a re-knock's summary with the user's previous
/// leave ahead of the knock, and a client reading the first member event about
/// itself would take the room for an invite.
#[tokio::test]
async fn a_knock_summary_reads_only_the_latest_own_membership() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let alice = user_id!("@alice:localhost");
	let room_id = room_id!("!knock:example.test");
	let member = |membership| {
		json!({
			"type": "m.room.member", "state_key": alice, "sender": alice,
			"content": {"membership": membership},
		})
	};

	let name_event = json!({
		"type": "m.room.name", "state_key": "", "sender": "@bob:example.test",
		"content": {"name": "Knock"},
	});

	let stored = json!([member("leave"), name_event, member("knock")]);

	services.db["userroomid_knockedstate"].put((alice, room_id), Json(&stored));

	let state_cache = &services.state_cache;
	let read = state_cache.knock_state(alice, room_id).await?;
	let listed: Vec<_> = state_cache
		.rooms_knocked_state(alice)
		.map(|(_, state)| state)
		.collect()
		.await;

	assert_eq!(json_events(&read)?, [name_event.clone(), member("knock")]);
	assert_eq!(listed.len(), 1);
	assert_eq!(json_events(&listed[0])?, [name_event, member("knock")]);

	Ok(())
}

/// A profile change keeps a recorded join position no later than the join it
/// replaces.
///
/// Any other join records its own position even while the user is joined, as a
/// replayed join does. A profile change after it then records one too. So does
/// a profile change over a legacy empty row or over no join row.
#[tokio::test]
async fn a_profile_change_keeps_the_join_position() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let state_cache = &services.state_cache;
	let alice = user_id!("@alice:localhost");
	let room_id = room_id!("!joined:example.test");
	let update = |membership, count| membership_update(room_id, alice, membership, count);
	let profile = |replaced, count| MembershipUpdate {
		replaced_join: Some(PduCount::Normal(replaced)),
		..update(MembershipState::Join, count)
	};

	let joined_after = async |update| {
		state_cache.update_membership(update).await?;
		state_cache.get_joined_count(room_id, alice).await
	};

	let join = |count| update(MembershipState::Join, count);

	assert_eq!(joined_after(join(1)).await?, 1, "a join recorded no position");
	assert_eq!(joined_after(profile(1, 2)).await?, 1, "a profile change moved the position");
	assert_eq!(joined_after(join(3)).await?, 3, "a join while joined kept the old position");
	assert_eq!(
		joined_after(profile(1, 4)).await?,
		4,
		"a profile change kept a later join's position"
	);

	services.db["roomuserid_joined"].put_raw((room_id, alice), b"");
	services.db["userroomid_joined"].put_raw((alice, room_id), b"");

	assert_eq!(
		joined_after(profile(4, 5)).await?,
		5,
		"a profile change kept a legacy row's empty position"
	);

	state_cache
		.update_membership(update(MembershipState::Leave, 6))
		.await?;

	assert_eq!(
		joined_after(profile(5, 7)).await.ok(),
		Some(7),
		"a profile change over no join row recorded none"
	);

	Ok(())
}

/// A server shares a room with a user through each joined or invited pairing
/// and through an invite one of its users sent.
///
/// Knocks, departures, bans and a rejected invite share nothing, on either
/// side, and neither does a server named only by another entry of the invite
/// state, or seen only in an invited room every local user has left.
#[tokio::test]
async fn a_server_shares_a_room_only_through_joins_and_invites() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let state_cache = &fixture.services.state_cache;
	let alice = user_id!("@alice:localhost");
	let joined = room_id!("!joined:example.test");
	let invitee = room_id!("!invitee:example.test");
	let inviter = room_id!("!inviter:example.test");
	let present = room_id!("!present:example.test");
	let coinvited = room_id!("!coinvited:example.test");
	let departed = room_id!("!departed:example.test");
	let rejected = room_id!("!rejected:example.test");
	let knocking = room_id!("!knocking:example.test");
	let banned = room_id!("!banned:example.test");
	let lapsed = room_id!("!lapsed:example.test");
	let frozen = room_id!("!frozen:example.test");
	let carol = user_id!("@carol:localhost");
	let invite = |sender: &str| {
		Some(stripped(&[
			json!({
				"type": "m.room.create",
				"state_key": "",
				"sender": "@founder:forged.test",
				"content": {"room_version": "11"},
			}),
			invite_event(alice.as_str(), sender),
		]))
	};

	let updates = [
		(joined, alice, MembershipState::Join, None),
		(joined, user_id!("@bob:joined.test"), MembershipState::Join, None),
		(invitee, alice, MembershipState::Join, None),
		(invitee, user_id!("@bob:invitee.test"), MembershipState::Invite, None),
		(inviter, alice, MembershipState::Invite, invite("@bob:inviter.test")),
		(present, carol, MembershipState::Join, None),
		(present, alice, MembershipState::Invite, invite(carol.as_str())),
		(present, user_id!("@bob:present.test"), MembershipState::Join, None),
		(coinvited, carol, MembershipState::Join, None),
		(coinvited, alice, MembershipState::Invite, invite(carol.as_str())),
		(coinvited, user_id!("@bob:coinvited.test"), MembershipState::Invite, None),
		(frozen, carol, MembershipState::Join, None),
		(frozen, user_id!("@dan:frozen.test"), MembershipState::Join, None),
		(frozen, user_id!("@eve:stale.test"), MembershipState::Invite, None),
		(frozen, carol, MembershipState::Leave, None),
		(frozen, alice, MembershipState::Invite, invite("@fay:sender.test")),
		(departed, alice, MembershipState::Join, None),
		(departed, user_id!("@bob:lapsed.test"), MembershipState::Join, None),
		(departed, alice, MembershipState::Leave, None),
		(rejected, alice, MembershipState::Invite, invite("@bob:lapsed.test")),
		(rejected, alice, MembershipState::Leave, None),
		(knocking, user_id!("@bob:lapsed.test"), MembershipState::Join, None),
		(knocking, alice, MembershipState::Knock, None),
		(banned, user_id!("@bob:lapsed.test"), MembershipState::Join, None),
		(banned, alice, MembershipState::Ban, None),
		(lapsed, alice, MembershipState::Join, None),
		(lapsed, user_id!("@carl:lapsed.test"), MembershipState::Knock, None),
		(lapsed, user_id!("@dan:lapsed.test"), MembershipState::Join, None),
		(lapsed, user_id!("@dan:lapsed.test"), MembershipState::Leave, None),
		(lapsed, user_id!("@eve:lapsed.test"), MembershipState::Ban, None),
	];

	for (count, (room_id, user_id, membership, last_state)) in (1..).zip(updates) {
		state_cache
			.update_membership(MembershipUpdate {
				last_state,
				..membership_update(room_id, user_id, membership, count)
			})
			.await?;
	}

	let expected = [
		(server_name!("joined.test"), true),
		(server_name!("invitee.test"), true),
		(server_name!("inviter.test"), true),
		(server_name!("present.test"), true),
		(server_name!("coinvited.test"), true),
		(server_name!("lapsed.test"), false),
		(server_name!("forged.test"), false),
		(server_name!("frozen.test"), false),
		(server_name!("stale.test"), false),
		(server_name!("sender.test"), true),
	];

	let wrong: Vec<_> = expected
		.into_iter()
		.stream()
		.filter_map(async |(server, shares)| {
			let answer = state_cache
				.server_shares_room_with(server, alice)
				.await;

			answer.ne(&shares).then_some(server.as_str())
		})
		.collect()
		.await;

	assert!(wrong.is_empty(), "wrong answers for {wrong:?}");

	Ok(())
}

#[tokio::test]
async fn a_lookup_read_before_a_membership_change_publishes_nothing() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let cache = &services.state_cache;
	let room = room_id!("!bridged:localhost");
	let user = user_id!("@bridged_a:localhost");
	let appservice = bridge()?;
	let id = &appservice.registration.id;

	set_membership(services, room, user, MembershipState::Join).await?;

	let (cached, generation) = cache.memoized(room, id);
	let stale = cache
		.try_appservice_in_room_uncached(room, &appservice)
		.await?;

	assert_eq!((cached, stale), (None, true), "a lookup misses the memo and reads the join");

	set_membership(services, room, user, MembershipState::Leave).await?;
	cache.memoize(room, id, generation, stale);

	assert_eq!(cache.memoized(room, id).0, None, "the leave's invalidation fences its answer");
	assert!(
		!cache
			.try_appservice_in_room(room, &appservice)
			.await?,
		"a later lookup reads the leave"
	);

	assert_eq!(cache.memoized(room, id).0, Some(false), "and memoizes it");

	Ok(())
}

/// A lookup that reads while an appended leave waits for the room's insert
/// lock publishes nothing once the leave commits.
///
/// Committing the leave advances the room's cache generation, so the earlier
/// lookup cannot cache its answer, and the next lookup reads the leave.
#[tokio::test]
async fn a_lookup_parked_across_an_appended_leave_publishes_nothing() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let cache = &services.state_cache;
	let room = room_id!("!appended:localhost");
	let (creator, bridged) = (user_id!("@creator:localhost"), user_id!("@bridged_b:localhost"));
	let appservice = bridge()?;
	let id = &appservice.registration.id;

	invite(services, room, creator, bridged).await?;

	let state_lock = services.state.mutex.lock(room).await;

	services
		.timeline
		.build_and_append_pdu(
			membership(bridged, MembershipState::Join),
			bridged,
			room,
			&state_lock,
		)
		.await?;

	let insert_lock = services.timeline.mutex_insert.lock(room).await;
	let leave = membership(bridged, MembershipState::Leave);
	let leave = services
		.timeline
		.build_and_append_pdu(leave, bridged, room, &state_lock);

	let mut leave = pin!(leave);

	assert!(pending_after(PARKED, leave.as_mut()).await, "the leave waits for the lock");

	let (cached, generation) = cache.memoized(room, id);
	let stale = cache
		.try_appservice_in_room_uncached(room, &appservice)
		.await?;

	assert_eq!((cached, stale), (None, true), "a lookup misses the memo and reads the join");

	drop(insert_lock);
	leave.await?;
	cache.memoize(room, id, generation, stale);

	assert_eq!(cache.memoized(room, id).0, None, "the leave's clearing fences its answer");
	assert!(
		!cache
			.try_appservice_in_room(room, &appservice)
			.await?,
		"a later lookup reads the leave"
	);

	Ok(())
}

#[tokio::test]
async fn a_lenient_lookup_reads_past_a_failed_read_and_memoizes_nothing() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let cache = &services.state_cache;
	let room = room_id!("!bridged:localhost");
	let user = user_id!("@bridged_a:localhost");
	let appservice = bridge()?;

	set_membership(services, room, user, MembershipState::Join).await?;

	// A member no read decodes, sorting before the bridged one.
	let unreadable = [room.as_bytes(), b"\xFF\x01\xFE".as_slice()].concat();

	services.db["roomuserid_joined"].insert(&unreadable, b"");

	let id = &appservice.registration.id;

	assert!(
		cache
			.try_appservice_in_room(room, &appservice)
			.await
			.is_err(),
		"a checked lookup fails at the unreadable member"
	);

	assert_eq!(cache.memoized(room, id).0, None, "and memoizes nothing");

	// With debug assertions a lenient read panics at the error it would skip.
	if cfg!(debug_assertions) {
		return Ok(());
	}

	assert!(
		cache.appservice_in_room(room, &appservice).await,
		"a lenient one reads past it to the bridged member"
	);

	assert!(
		cache
			.appservice_in_room_uncached(room, &appservice)
			.await,
		"as does the uncached one"
	);

	assert_eq!(
		cache.memoized(room, id).0,
		None,
		"leaving the memo without an answer read past a failure"
	);

	Ok(())
}

fn invite_event(invitee: &str, sender: &str) -> JsonValue {
	json!({
		"type": "m.room.member",
		"state_key": invitee,
		"sender": sender,
		"content": {"membership": "invite"},
	})
}

fn stripped(events: &[JsonValue]) -> StrippedState {
	events
		.iter()
		.map(|event| {
			Raw::new(event)
				.expect("valid json")
				.cast_unchecked()
		})
		.collect()
}

#[test]
fn invite_sender_from_stripped_state() {
	let invite_state = stripped(&[
		json!({
			"type": "m.room.create",
			"state_key": "",
			"sender": "@founder:example.org",
			"content": {"room_version": "11", "creator": "@founder:example.org"},
		}),
		invite_event("@invitee:here.example", "@inviter:there.example"),
	]);

	let sender = invite_sender(user_id!("@invitee:here.example"), &invite_state);

	assert_eq!(sender.as_deref(), Some(user_id!("@inviter:there.example")));
	assert_eq!(invite_sender(user_id!("@other:here.example"), &invite_state), None);
}

#[test]
fn invite_sender_prefers_the_appended_genuine_event() {
	let invite_state = stripped(&[
		invite_event("@invitee:here.example", "@forged:there.example"),
		invite_event("@invitee:here.example", "@inviter:there.example"),
	]);

	let sender = invite_sender(user_id!("@invitee:here.example"), &invite_state);

	assert_eq!(sender.as_deref(), Some(user_id!("@inviter:there.example")));
}

#[test]
fn invite_sender_tolerates_undeserializable_events() {
	let invite_state = stripped(&[json!({"type": "m.room.member"})]);

	assert_eq!(invite_sender(user_id!("@invitee:here.example"), &invite_state), None);
}

#[test]
fn invite_sender_reads_an_escaped_state_key() -> Result {
	// Raw JSON keeps the escape that a serializer would drop.
	let escaped = concat!(
		r#"{"type":"m.room.member","state_key":"\u0040invitee:here.example","#,
		r#""sender":"@inviter:there.example","content":{"membership":"invite"}}"#,
	);

	let invite_state = [Raw::from_json_string(escaped.to_owned())?];
	let sender = invite_sender(user_id!("@invitee:here.example"), &invite_state);

	assert_eq!(sender.as_deref(), Some(user_id!("@inviter:there.example")));

	Ok(())
}
