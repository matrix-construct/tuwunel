//! Tests the accessor's reads of a room's current state and of an event's state.
//!
//! The room holds each of its states in both stores, so a read over a manifold
//! version is compared with the same read over the equal legacy snapshot.

use std::{collections::BTreeMap, fmt::Debug};

use futures::{FutureExt, Stream, TryFutureExt, TryStreamExt};
use ruma::{
	CanonicalJsonObject, RoomId, ServerName, UserId,
	events::{StateEventType, room::member::MembershipState},
	int, server_name, user_id,
};
use serde_json::{from_value, to_value};
use tuwunel_core::{Result, config::Figment, itertools::Itertools};
use tuwunel_matrix::{Event, Pdu};

use super::Service;
use crate::test_utils::{
	fixture, mixed_fixture, mixed_route, owned_id, set_membership, set_room_state,
};

/// Pairs a read's name with its answer.
///
/// A successful read is compared by its value as shown, and a failed one only by
/// whether the item was absent, as the stores describe other failures
/// differently.
type Answer = (&'static str, Result<String, bool>);

#[derive(Debug, PartialEq)]
struct UserReads {
	sees: bool,
	tried: bool,
	membership: MembershipState,
	erased: bool,
	pruned: bool,
	tried_pruned: bool,
}

// Each count is of the handles a check resolved: one, however many members it reads.
#[derive(Debug, PartialEq)]
struct ServerReads {
	sees: (usize, bool),
	joined: (usize, bool),
	whole: bool,
}

/// Drives each read of a room's current state.
///
/// The keys of the cells the room lacks are interned first, so a read answers
/// their absence from the state and not from the short ID dictionary.
#[tokio::test]
async fn current_state_reads_route_by_the_pointer() -> Result {
	let Some((fixture, mixed)) = mixed_fixture().await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let absent = [
		StateEventType::RoomCanonicalAlias,
		StateEventType::RoomJoinRules,
		StateEventType::RoomAvatar,
		StateEventType::RoomGuestAccess,
		StateEventType::RoomEncryption,
		StateEventType::RoomPowerLevels,
	];

	for event_type in &absent {
		services
			.short
			.get_or_create_shortstatekey(event_type, "")
			.await?;
	}

	set_room_state(services, &mixed.room_id, mixed.legacy[1]).await;

	let expected = current_reads(&services.state_accessor, &mixed.room_id).await;

	set_room_state(services, &mixed.room_id, mixed.manifold[1]).await;

	let answers = current_reads(&services.state_accessor, &mixed.room_id).await;
	let failed = expected
		.iter()
		.filter(|(_, answer)| *answer == Err(false))
		.count();

	assert_eq!(failed, 0, "a read of the snapshot failed: {expected:?}");
	assert_eq!(answers, expected, "the same state's reads, on the manifold");

	Ok(())
}

/// Drives each read of the state at an event.
///
/// The erasure reads are `erased_for`, `erased_view`, `try_erased_view` and
/// `erased_for_server`, over a message whose sender is erased. The members of
/// the server are recorded as joined, so its checks read their memberships.
#[tokio::test]
async fn event_reads_route_by_the_event_state() -> Result {
	let config = Figment::new().merge(("rooms.redaction.enforce_erasure_over_federation", true));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let accessor = &services.state_accessor;
	let mixed = mixed_route(services).await?;
	let (alice, bob) = (user_id!("@alice:localhost"), user_id!("@bob:localhost"));

	for user_id in [alice, bob] {
		set_membership(services, &mixed.room_id, user_id, MembershipState::Join).await?;
	}

	services.users.set_erased(alice);

	let message = services.timeline.get_pdu(&mixed.message).await?;
	let sent = services
		.short
		.get_shorteventid(&mixed.message)
		.await?;

	let servers = [(server_name!("localhost"), true), (server_name!("remote.example"), false)];
	let bases = [mixed.legacy, mixed.manifold]
		.into_iter()
		.flat_map(|bases| bases.into_iter().enumerate());

	for (index, base) in bases {
		services.state.put_event_state((sent, base));

		// Bob has left in the second state alone.
		let users = [(alice, true), (bob, index != 1), (user_id!("@dave:localhost"), false)];

		for (user_id, joined) in users {
			let reads = user_reads(accessor, &message, user_id).await?;

			assert_eq!(
				reads,
				expected_user_reads(joined),
				"{user_id}'s reads of the event at {base}"
			);
		}

		for (origin, joined) in servers {
			let reads = server_reads(accessor, &message, origin).await?;

			assert_eq!(
				reads,
				expected_server_reads(joined),
				"{origin}'s reads of the event at {base}"
			);
		}
	}

	Ok(())
}

#[tokio::test]
async fn power_levels_resolve_the_pointer_once() -> Result {
	let Some((fixture, mixed)) = mixed_fixture().await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let accessor = &services.state_accessor;

	set_room_state(services, &mixed.room_id, mixed.manifold[1]).await;

	let (resolved, levels) = accessor
		.resolutions(accessor.get_power_levels(&mixed.room_id))
		.await;

	let levels = levels?;
	let creator = user_id!("@alice:localhost").to_owned();

	assert_eq!(levels.users, BTreeMap::from([(creator, int!(100))]), "the creator's level");
	assert_eq!(levels.users_default, int!(0), "every other user's level");
	assert_eq!(resolved, 1, "the create and the power levels read by one resolution");

	Ok(())
}

#[tokio::test]
async fn read_power_levels_resolves_the_pointer_once() -> Result {
	let Some((fixture, mixed)) = mixed_fixture().await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let accessor = &services.state_accessor;

	set_room_state(services, &mixed.room_id, mixed.manifold[1]).await;

	let (resolved, levels) = accessor
		.resolutions(accessor.read_power_levels(&mixed.room_id))
		.await;

	let (levels, read) = levels?;
	let creator = user_id!("@alice:localhost").to_owned();

	assert!(read.is_ok(), "an absent power levels event counts as read: {read:?}");
	assert_eq!(levels.users, BTreeMap::from([(creator, int!(100))]), "the creator's level");
	assert_eq!(levels.users_default, int!(0), "every other user's level");
	assert_eq!(resolved, 1, "the create and the power levels read by one resolution");

	Ok(())
}

async fn current_reads(accessor: &Service, room_id: &RoomId) -> Vec<Answer> {
	let alice = user_id!("@alice:localhost");
	let (create, member) = (&StateEventType::RoomCreate, &StateEventType::RoomMember);
	let topic = accessor
		.room_state_get_content::<CanonicalJsonObject>(room_id, &StateEventType::RoomTopic, "")
		.await;

	let created = accessor
		.room_state_get(room_id, create, "")
		.map_ok(|pdu| owned_id(&pdu))
		.await;

	let created_id = accessor
		.room_state_get_id(room_id, create, "")
		.await;

	let of_type = accessor
		.room_state_type_pdus(room_id, member)
		.map_ok(|pdu| owned_id(&pdu));

	let of_type = listed(of_type).await;
	let full = accessor
		.room_state_full(room_id)
		.map_ok(|(key, pdu)| (key, owned_id(&pdu)));

	let full = listed(full).await;
	let pdus = accessor
		.room_state_full_pdus(room_id)
		.map_ok(|pdu| owned_id(&pdu));

	let pdus = listed(pdus).await;
	let keys_with_ids = listed(accessor.room_state_keys_with_ids(room_id, member)).await;
	let keys = listed(accessor.room_state_keys(room_id, member)).await;
	let create_event = accessor
		.get_create(room_id)
		.map_ok(|create| create.event_id().to_owned())
		.await;

	let power_levels = accessor
		.get_power_levels(room_id)
		.map_ok(|levels| (levels.users, levels.users_default))
		.await;

	let read_power_levels = accessor
		.read_power_levels(room_id)
		.map_ok(|(levels, read)| (levels.users, levels.users_default, read.is_ok()))
		.await;

	let world_readable = accessor.is_world_readable(room_id).await;
	let visibility = accessor.get_history_visibility(room_id).await;
	let guests = accessor.guest_can_join(room_id).await;
	let join_rules = accessor.get_join_rules(room_id).await;
	let encrypted = accessor.is_encrypted_room(room_id).await;
	let federating = accessor.is_federating(room_id).await;

	vec![
		("room_state_get_content", shown(topic)),
		("room_state_get", shown(created)),
		("room_state_get_id", shown(created_id)),
		("room_state_type_pdus", of_type),
		("room_state_full", full),
		("room_state_full_pdus", pdus),
		("room_state_keys_with_ids", keys_with_ids),
		("room_state_keys", keys),
		("get_create", shown(create_event)),
		("get_name", shown(accessor.get_name(room_id).await)),
		("get_avatar", shown(accessor.get_avatar(room_id).await)),
		("get_member", shown(accessor.get_member(room_id, alice).await)),
		("is_world_readable", shown(Ok(world_readable))),
		("get_history_visibility", shown(Ok(visibility))),
		("guest_can_join", shown(Ok(guests))),
		("get_canonical_alias", shown(accessor.get_canonical_alias(room_id).await)),
		("read_canonical_alias", shown(accessor.read_canonical_alias(room_id).await)),
		("get_room_topic", shown(accessor.get_room_topic(room_id).await)),
		("get_join_rules", shown(Ok(join_rules))),
		("get_room_type", shown(accessor.get_room_type(room_id).await)),
		("get_room_encryption", shown(accessor.get_room_encryption(room_id).await)),
		("is_encrypted_room", shown(Ok(encrypted))),
		("get_power_levels", shown(power_levels)),
		("read_power_levels", shown(read_power_levels)),
		("is_federating", shown(Ok(federating))),
	]
}

fn listed<Items, T>(items: Items) -> impl Future<Output = Result<String, bool>>
where
	Items: Stream<Item = Result<T>>,
	T: Debug + Ord,
{
	let in_order = |items: Vec<T>| {
		items
			.into_iter()
			.sorted_unstable()
			.collect::<Vec<_>>()
	};

	items.try_collect().map_ok(in_order).map(shown)
}

fn shown<T: Debug>(read: Result<T>) -> Result<String, bool> {
	read.map(|value| format!("{value:?}"))
		.map_err(|error| error.is_not_found())
}

async fn user_reads(accessor: &Service, message: &Pdu, user_id: &UserId) -> Result<UserReads> {
	let sees = accessor
		.user_can_see_event(user_id, message)
		.await;

	let tried = accessor
		.try_user_can_see_event(user_id, message)
		.await?;

	let membership = accessor
		.user_membership_at_pdu(user_id, message)
		.await;

	let erased = accessor.erased_for(user_id, message).await;
	let pruned = accessor.erased_view(user_id, message).await;
	let tried_pruned = accessor.try_erased_view(user_id, message).await?;

	Ok(UserReads {
		sees,
		tried,
		membership,
		erased,
		pruned: pruned.is_some(),
		tried_pruned: tried_pruned.is_some(),
	})
}

fn expected_user_reads(joined: bool) -> UserReads {
	let hidden = !joined;
	let membership = if joined {
		MembershipState::Join
	} else {
		MembershipState::Leave
	};

	UserReads {
		sees: joined,
		tried: joined,
		membership,
		erased: hidden,
		pruned: hidden,
		tried_pruned: hidden,
	}
}

async fn server_reads(
	accessor: &Service,
	message: &Pdu,
	origin: &ServerName,
) -> Result<ServerReads> {
	let (room_id, event_id) = (message.room_id(), message.event_id());
	let pdu: CanonicalJsonObject = from_value(to_value(message)?)?;
	let sees = accessor
		.resolutions(accessor.server_can_see_event(origin, room_id, event_id))
		.await;

	let joined = accessor
		.resolutions(accessor.server_joined_at_pdu(origin, event_id))
		.await;

	let served = accessor
		.erased_for_server(origin, pdu.clone())
		.await;

	Ok(ServerReads { sees, joined, whole: served == pdu })
}

fn expected_server_reads(joined: bool) -> ServerReads {
	let once = (1, joined);

	ServerReads { sees: once, joined: once, whole: joined }
}
