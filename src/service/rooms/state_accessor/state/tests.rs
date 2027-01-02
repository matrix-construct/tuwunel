//! Tests the state accessor's by-handle reads over seeded snapshots.
//!
//! A state holds its events' short IDs alone. Deleting an event's reverse mapping
//! after the state is saved tells an entry's presence apart from whether its event
//! ID resolves.

mod complete;
mod expected;
mod missing;

use futures::{StreamExt, TryFutureExt, TryStreamExt, future::try_join3};
use ruma::{
	CanonicalJsonObject, EventId, OwnedEventId, RoomId, UserId, event_id,
	events::{
		StateEventType,
		room::{history_visibility::HistoryVisibility, member::MembershipState},
	},
	room_id, user_id,
};
use serde_json::json;
use tuwunel_core::{
	Result, at,
	config::Figment,
	utils::{IterStream, result::NotFound, stream::Tools},
};
use tuwunel_database::serialize_key;
use tuwunel_matrix::{EventTypeExt, StateKey, TypeStateKey};

use self::expected::{
	cell_reads as expected_cell_reads, full_reads as expected_full_reads,
	member_reads as expected_member_reads, type_reads as expected_type_reads,
};
use super::KeyedEntry;
use crate::{
	Services,
	rooms::{
		manifold::{
			key::{MainKey, Position, SideKey},
			tests::{collected, damage_checked, oracle::cell},
		},
		short::{ShortEventId, ShortStateHash},
		state_accessor::{Base, Service},
	},
	test_utils::{
		fixture, manifold_cells, manifold_fixture, missed, owned_id, refused, save_room_state,
		state_cell, store_state_event, unmap_event,
	},
};

type Cell<'a> = (&'a StateEventType, &'a str, &'a EventId);

// What each read of one cell answers at a base, `None` where it is not found.
#[derive(Debug, Default, PartialEq)]
struct CellReads {
	shorteventid: Option<ShortEventId>,
	event_id: Option<OwnedEventId>,
	pdu: Option<OwnedEventId>,
	content: Option<CanonicalJsonObject>,
	tried_content: Option<CanonicalJsonObject>,
	contained: bool,
}

#[derive(Debug, PartialEq)]
struct MemberReads {
	membership: MembershipState,
	tried: MembershipState,
	joined: bool,
	invited: bool,
}

// Sorted, as the expected reads are.
#[derive(Debug, PartialEq)]
struct TypeReads {
	shorteventids: Vec<(StateKey, ShortEventId)>,
	event_ids: Vec<(StateKey, OwnedEventId)>,
	state_keys: Vec<StateKey>,
	pdus: Vec<OwnedEventId>,
}

// Sorted, as `TypeReads` is.
#[derive(Debug, PartialEq)]
struct FullReads {
	shorteventids: Vec<ShortEventId>,
	event_ids: Vec<OwnedEventId>,
	of_alice_alone: Vec<OwnedEventId>,
	keyed: Vec<KeyedEntry>,
	pdus: Vec<OwnedEventId>,
	full: Vec<(TypeStateKey, OwnedEventId)>,
}

/// A handle no snapshot is saved under.
const UNSAVED: ShortStateHash = 1 << 40;

#[tokio::test]
async fn contains_reads_one_cell() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let accessor = &services.state_accessor;
	let (create, topic) = (StateEventType::RoomCreate, StateEventType::RoomTopic);
	let shortstatehash = snapshot(services, &[(&create, "", event_id!("$create"))]).await?;

	assert!(
		accessor
			.state_contains(shortstatehash, &create, "")
			.await,
		"the create's cell is absent"
	);

	assert!(
		!accessor
			.state_contains(shortstatehash, &topic, "")
			.await,
		"a cell the state lacks is present"
	);

	assert!(
		!accessor
			.state_contains(UNSAVED, &create, "")
			.await,
		"an unsaved snapshot holds a cell"
	);

	Ok(())
}

#[tokio::test]
async fn keyless_reads_cover_every_entry() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let accessor = &services.state_accessor;
	let member = StateEventType::RoomMember;
	let (create, unmapped, b, topic) = (
		event_id!("$create"),
		event_id!("$unmapped"),
		event_id!("$b"),
		event_id!("$topic"),
	);

	let cells = [
		(&StateEventType::RoomCreate, "", create),
		(&StateEventType::RoomTopic, "", topic),
		(&member, "@a:localhost", unmapped),
		(&member, "@b:localhost", b),
	];

	let shortstatehash = snapshot(services, &cells).await?;

	// The state's own order, the members ahead of the topic.
	let entries: Vec<_> = [create, unmapped, b, topic]
		.into_iter()
		.try_stream()
		.and_then(async |event_id| services.short.get_shorteventid(event_id).await)
		.try_collect()
		.await?;

	unmap_event(services, unmapped).await?;

	let shorteventids: Vec<_> = accessor
		.state_full_shorteventids(shortstatehash)
		.try_collect()
		.await?;

	let event_ids: Vec<_> = accessor
		.state_full_event_ids(shortstatehash)
		.collect()
		.await;

	assert_eq!(shorteventids, entries, "the short event IDs are not every entry's, in order");
	assert_eq!(
		event_ids,
		[create, b, topic].map(ToOwned::to_owned),
		"the event IDs are not the resolvable ones, in snapshot order"
	);

	Ok(())
}

#[tokio::test]
async fn each_omitted_member_removes_one_occurrence() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let accessor = &services.state_accessor;
	let (member, pinned) = (StateEventType::RoomMember, StateEventType::RoomPinnedEvents);
	let (custom, custom_event) = (StateEventType::from("org.example.cell"), event_id!("$custom"));
	let (joiner, hero) = (user_id!("@joiner:localhost"), user_id!("@hero:localhost"));
	let (create, joined) = (event_id!("$create"), event_id!("$joiner"));
	let (heroic, bad) = (event_id!("$hero"), event_id!("$bad"));
	let twin = event_id!("$twin");
	let cells = [
		(&StateEventType::RoomCreate, "", create),
		(&member, joiner.as_str(), joined),
		(&member, hero.as_str(), heroic),
		(&member, "@other:localhost", event_id!("$other")),
		(&custom, "@other:localhost", custom_event),
		(&member, "not-a-user", bad),
		(&StateEventType::RoomTopic, "", event_id!("$unmapped")),
		(&member, "@twin:localhost", twin),
		(&member, "@twin2:localhost", twin),
		(&pinned, "", twin),
	];

	let shortstatehash = snapshot(services, &cells).await?;

	unmap_event(services, event_id!("$unmapped")).await?;

	let omit = |user_id: &UserId| user_id != joiner && user_id != hero;
	let retained = accessor.state_full_event_ids_omitting_members(shortstatehash, omit);
	let retained: Vec<_> = retained.collect_sorted().await;
	let retained_all = accessor.state_full_event_ids_omitting_members(shortstatehash, |_| false);
	let retained_all: Vec<_> = retained_all.collect_sorted().await;
	let every: Vec<_> = accessor
		.state_full_event_ids(shortstatehash)
		.collect_sorted()
		.await;

	assert_eq!(
		retained,
		[bad, create, custom_event, heroic, joined, twin].map(ToOwned::to_owned),
		"the read is not every resolvable event less one occurrence per omitted member"
	);

	assert_eq!(retained_all, every, "omitting no member is not the key-less read");

	Ok(())
}

#[tokio::test]
async fn keyed_reads_give_each_entry_its_key() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let accessor = &services.state_accessor;
	let (create, topic) = (StateEventType::RoomCreate, StateEventType::RoomTopic);
	let member = StateEventType::RoomMember;
	let (created, t2, a) = (event_id!("$create"), event_id!("$t2"), event_id!("$a"));
	let earlier = [(&create, "", created), (&topic, "", event_id!("$t1"))];
	let later = [(&create, "", created), (&topic, "", t2), (&member, "@a:localhost", a)];

	let before = snapshot(services, &earlier).await?;
	let after = snapshot(services, &later).await?;
	let short = &services.short;
	let (short_create, short_t2, short_a) = try_join3(
		short.get_shorteventid(created),
		short.get_shorteventid(t2),
		short.get_shorteventid(a),
	)
	.await?;

	let full: Vec<_> = accessor
		.state_full_keyed(after)
		.try_collect()
		.await?;

	let unsaved: Vec<_> = accessor.state_full_keyed(UNSAVED).collect().await;

	let added: Vec<_> = accessor
		.state_added_keyed((before, after))
		.collect()
		.await;

	let created = (create.with_state_key(""), short_create);
	let joined = (member.with_state_key("@a:localhost"), short_a);
	let retitled = (topic.with_state_key(""), short_t2);

	assert_eq!(
		full,
		[created, joined.clone(), retitled.clone()],
		"the entries are not every one beside its key, in snapshot order"
	);

	assert!(
		matches!(unsaved.as_slice(), [Err(_)]),
		"an unsaved snapshot is not one error: {unsaved:?}"
	);

	assert_eq!(added, [joined, retitled], "the added entries are not the member and the topic");

	Ok(())
}

#[tokio::test]
async fn point_reads_route_by_meta_row() -> Result {
	let Some((fixture, seeded)) = manifold_fixture().await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let accessor = &services.state_accessor;
	let alice = user_id!("@alice:localhost");
	let (join, leave) = (&MembershipState::Join, &MembershipState::Leave);
	let users = [
		(alice, [join; 3]),
		(user_id!("@bob:localhost"), [join, leave, join]),
		(user_id!("@carol:localhost"), [leave, leave, join]),
		(user_id!("@dave:localhost"), [leave; 3]),
	];

	let visibilities =
		[HistoryVisibility::Joined, HistoryVisibility::Joined, HistoryVisibility::Invited];

	for (index, handle) in seeded.versions.into_iter().enumerate() {
		let version = &accessor.route(handle).await?;

		for (event_type, state_key, held) in manifold_cells() {
			let cell = (&event_type, state_key);
			let expected = expected_cell_reads(services, held[index]).await?;
			let by_handle = cell_reads(accessor, handle, cell).await;
			let by_version = cell_reads(accessor, version, cell).await;

			assert!(
				holds(&by_handle, &expected),
				"{event_type} {state_key:?} at {handle}: {by_handle:?}, not {expected:?}"
			);

			assert!(
				holds(&by_version, &expected),
				"{event_type} {state_key:?} by the version of {handle}: {by_version:?}"
			);
		}

		for (user_id, memberships) in users {
			let expected = expected_member_reads(memberships[index]);
			let by_handle = member_reads(accessor, handle, user_id).await?;
			let by_version = member_reads(accessor, version, user_id).await?;

			assert_eq!(by_handle, expected, "{user_id} at {handle}");
			assert_eq!(by_version, expected, "{user_id} by the version of {handle}");
		}

		let expected = &visibilities[index];
		let answers = [
			accessor.try_history_visibility(handle).await?,
			accessor.try_history_visibility(version).await?,
			accessor.history_visibility(handle).await,
			accessor.history_visibility(version).await,
		];

		assert!(
			answers.iter().all(|answer| answer.eq(expected)),
			"{handle} answered {answers:?}, not {expected:?}"
		);
	}

	let first = seeded.versions[0];
	let version = &accessor.route(first).await?;
	let by_handle = accessor
		.resolutions(accessor.user_was_joined(first, alice))
		.await;

	let by_version = accessor
		.resolutions(accessor.user_was_joined(version, alice))
		.await;

	assert_eq!(by_handle, (1, true), "a read by handle resolves it once, at its root");
	assert_eq!(by_version, (0, true), "a read by version resolves nothing");

	Ok(())
}

/// A handle resolves to its version, one without a version misses, and a failed
/// read is its own error.
///
/// Taken for a miss, the failed read would show a state as lost.
#[tokio::test]
async fn route_resolves_a_version_or_misses() -> Result {
	let Some((fixture, seeded)) = manifold_fixture().await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let accessor = &services.state_accessor;

	for handle in seeded.versions {
		let version = accessor.route(handle).await?;
		let named = services.manifold.resolve(handle).await?;

		assert_eq!(Some(version), named, "the version of {handle}");
	}

	let unsaved = accessor.route(UNSAVED).await;

	assert!(missed(&unsaved), "a handle without a version resolved: {unsaved:?}");

	services.manifold.meta_read.fail();

	let failed = accessor.route(UNSAVED).await;

	assert!(refused(&failed), "a failed read of {UNSAVED} answered {failed:?}");

	Ok(())
}

#[tokio::test]
async fn a_failed_route_fails_the_read() -> Result {
	let Some((fixture, seeded)) = manifold_fixture().await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let accessor = &services.state_accessor;
	let second = seeded.versions[1];
	let create = StateEventType::RoomCreate;
	let version = &accessor.route(second).await?;
	let created = services
		.short
		.get_shorteventid(event_id!("$create"))
		.await?;

	services.manifold.meta_read.fail();

	for handle in [UNSAVED, second] {
		let read = accessor
			.state_get_shortid(handle, &create, "")
			.await;

		assert!(refused(&read), "{handle} answered {read:?} without its version");

		let of_type = accessor.state_keys_with_shortids(handle, &create);
		let of_type: Vec<_> = of_type.collect().await;
		let full: Vec<_> = accessor.state_full_keyed(handle).collect().await;
		let keyless: Vec<_> = accessor
			.state_full_shorteventids(handle)
			.collect()
			.await;

		assert!(matches!(of_type.as_slice(), [Err(_)]), "{handle}'s type read: {of_type:?}");
		assert!(matches!(full.as_slice(), [Err(_)]), "{handle}'s keyed read: {full:?}");
		assert!(matches!(keyless.as_slice(), [Err(_)]), "{handle}'s keyless read: {keyless:?}");
	}

	let read = accessor
		.state_get_shortid(version, &create, "")
		.await;

	let full: Vec<_> = accessor.state_full_keyed(version).collect().await;
	let cells = full.iter().filter(|entry| entry.is_ok()).count();

	assert!(
		read.as_ref().is_ok_and(|read| read.eq(&created)),
		"a read on {version:?} resolved it again: {read:?}"
	);

	assert_eq!(cells, 7, "a full read on {version:?} resolved it again: {full:?}");

	Ok(())
}

#[tokio::test]
async fn type_reads_route_by_meta_row() -> Result {
	let Some((fixture, seeded)) = manifold_fixture().await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let accessor = &services.state_accessor;
	let member = StateEventType::RoomMember;
	let event_types = [
		member.clone(),
		StateEventType::RoomTopic,
		StateEventType::RoomTombstone,
		"org.example.cell".into(),
	];

	for (index, handle) in seeded.versions.into_iter().enumerate() {
		let version = &accessor.route(handle).await?;

		for event_type in &event_types {
			let expected = expected_type_reads(services, index, event_type).await?;
			let by_handle = type_reads(accessor, handle, event_type).await?;
			let by_version = type_reads(accessor, version, event_type).await?;

			assert_eq!(by_handle, expected, "{event_type} at {handle}");
			assert_eq!(by_version, expected, "{event_type} by the version of {handle}");
		}
	}

	let first = seeded.versions[0];
	let version = &accessor.route(first).await?;
	let by_handle = accessor.state_type_pdus(first, &member).count();
	let by_version = accessor.state_type_pdus(version, &member).count();

	assert_eq!(
		accessor.resolutions(by_handle).await,
		(1, 2),
		"a type read resolves its handle once, and the first state holds two members"
	);

	assert_eq!(
		accessor.resolutions(by_version).await,
		(0, 2),
		"a type read by version resolves nothing"
	);

	Ok(())
}

#[tokio::test]
async fn full_reads_route_by_meta_row() -> Result {
	let Some((fixture, seeded)) = manifold_fixture().await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let accessor = &services.state_accessor;

	assert_full_reads(services, seeded.versions).await?;

	let retained = accessor
		.state_full_event_ids_omitting_members(seeded.versions[0], |_| true)
		.count();

	assert_eq!(
		accessor.resolutions(retained).await,
		(1, 5),
		"the omitting read resolves its handle once for both of its reads"
	);

	Ok(())
}

/// Asserts that each full read of the manifold room's states gives what the state
/// holds, by its handle and by its version.
///
/// A state's place in `states` names the cells expected of it.
async fn assert_full_reads(services: &Services, states: [ShortStateHash; 3]) -> Result {
	let accessor = &services.state_accessor;

	for (index, handle) in states.into_iter().enumerate() {
		let version = &accessor.route(handle).await?;
		let expected = expected_full_reads(services, index).await?;
		let by_handle = full_reads(accessor, handle).await?;
		let by_version = full_reads(accessor, version).await?;

		assert_eq!(by_handle, expected, "the state at {handle}");
		assert_eq!(by_version, expected, "the state by the version of {handle}");
	}

	Ok(())
}

/// A full read at the room's pointer answers from its current state, and one of
/// any other state from that state's own rows.
///
/// The chain's row of the second state's topic is deleted, so the chain would give
/// the first state's topic there.
#[tokio::test]
async fn full_reads_at_the_pointer_read_current_state() -> Result {
	let Some((fixture, seeded)) = manifold_fixture().await? else {
		return Ok(());
	};

	let services = &fixture.services;

	seeded.drop_chain_row(services, 1, ("m.room.topic", ""))?;

	assert_full_reads(services, seeded.versions).await
}

#[tokio::test]
async fn a_damaged_manifold_cell_is_its_own_error() -> Result {
	let Some((fixture, seeded)) = manifold_fixture().await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let accessor = &services.state_accessor;
	let [chain, _, side] = seeded.versions;
	let (topic, custom) = (StateEventType::RoomTopic, StateEventType::from("org.example.cell"));
	let long: MainKey<'_> = (&seeded.room_id, "org.example.cell", "aa", Position(chain));
	let retopic: SideKey<'_> = (&seeded.room_id, side, "m.room.topic", "", Position(side));

	services.db["roomcellposition_shorteventid"].insert(&serialize_key(long)?, [1_u8, 2, 3]);

	let short = services
		.short
		.get_shorteventid(event_id!("$short"))
		.await?;

	let chain_cells = [
		Some(cell("m.room.create", "")),
		Some(cell("m.room.history_visibility", "")),
		Some(cell("m.room.member", "@alice:localhost")),
		Some(cell("m.room.member", "@bob:localhost")),
		Some(cell("m.room.topic", "")),
		None,
		Some(cell("org.example.cell", "a")),
	];

	assert_eq!(
		keys(collected(accessor.state_full_keyed(chain)).await),
		chain_cells,
		"a damaged cell is one error in its place, and the cells after it are read"
	);

	assert_eq!(
		collected(accessor.state_keys_with_shortids(chain, &custom)).await,
		[None, Some(("a".into(), short))],
		"and likewise among its type's cells"
	);

	let point = accessor
		.state_get_shortid(chain, &custom, "aa")
		.await;

	assert_eq!(damage_checked(point), None, "a point read of it is an error");

	services.db["roomgroupcellposition_shorteventid"]
		.insert(&serialize_key(retopic)?, [1_u8, 2, 3]);

	let side_cells = [
		Some(cell("m.room.create", "")),
		Some(cell("m.room.history_visibility", "")),
		Some(cell("m.room.member", "@alice:localhost")),
		Some(cell("m.room.member", "@bob:localhost")),
		Some(cell("m.room.member", "@carol:localhost")),
		None,
		None,
	];

	assert_eq!(
		keys(collected(accessor.state_full_keyed(side)).await),
		side_cells,
		"a side version's damaged topic hides its anchor's, whose own damaged cell follows"
	);

	let point = accessor.state_get_shortid(side, &topic, "").await;

	assert_eq!(damage_checked(point), None, "a point read of the topic is an error");

	Ok(())
}

/// A member event joins its user by its content alone.
///
/// One that the store lacks is an error that is no not-found: a state names the
/// event, so a caller taking it for an absent member would pass over a loss.
#[tokio::test]
#[tracing::instrument(level = "debug")]
async fn a_member_event_joins_by_its_content() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let accessor = &services.state_accessor;
	let user = user_id!("@member:localhost");
	let cell = (&StateEventType::RoomMember, user.as_str());
	let joined = async |event_id, content| {
		store_state_event(services, room(), event_id, user, cell, &content).await?;
		accessor
			.try_event_joined(services.short.get_shorteventid(event_id).await?)
			.await
	};

	let (join, leave) = (event_id!("$join"), event_id!("$leave"));

	assert!(joined(join, json!({ "membership": "join" })).await?, "a join");
	assert!(!joined(leave, json!({ "membership": "leave" })).await?, "a leave");
	assert!(
		!joined(event_id!("$empty"), json!({})).await?,
		"content that does not deserialize"
	);

	let shorteventid = services.short.get_shorteventid(join).await?;

	services.db["eventid_outlierpdu"].remove(join);

	let lost = accessor.try_event_joined(shorteventid).await;

	assert!(
		lost.is_err_and(|error| !error.is_not_found()),
		"an event the store lacks is an error, not one that is not found"
	);

	Ok(())
}

async fn cell_reads<'a, Handle>(
	accessor: &Service,
	base: Handle,
	(event_type, state_key): (&StateEventType, &str),
) -> Result<CellReads>
where
	Handle: Into<Base<'a>> + Copy + Send,
{
	let shorteventid = accessor
		.state_get_shortid(base, event_type, state_key)
		.await
		.optional()?;

	let event_id = accessor
		.state_get_id(base, event_type, state_key)
		.await
		.optional()?;

	let pdu = accessor
		.state_get(base, event_type, state_key)
		.map_ok(|pdu| owned_id(&pdu))
		.await
		.optional()?;

	let content = accessor
		.state_get_content(base, event_type, state_key)
		.await
		.optional()?;

	let tried_content = accessor
		.try_state_get_content(base, event_type, state_key)
		.await?;

	let contained = accessor
		.state_contains(base, event_type, state_key)
		.await;

	Ok(CellReads {
		shorteventid,
		event_id,
		pdu,
		content,
		tried_content,
		contained,
	})
}

fn holds(reads: &Result<CellReads>, expected: &CellReads) -> bool {
	reads
		.as_ref()
		.is_ok_and(|reads| reads == expected)
}

async fn member_reads<'a, Handle>(
	accessor: &Service,
	base: Handle,
	user_id: &UserId,
) -> Result<MemberReads>
where
	Handle: Into<Base<'a>> + Copy + Send,
{
	let membership = accessor.user_membership(base, user_id).await;
	let tried = accessor
		.try_user_membership(base, user_id)
		.await?;

	let joined = accessor.user_was_joined(base, user_id).await;
	let invited = accessor.user_was_invited(base, user_id).await;

	Ok(MemberReads { membership, tried, joined, invited })
}

async fn type_reads<'a, Handle>(
	accessor: &'a Service,
	base: Handle,
	event_type: &'a StateEventType,
) -> Result<TypeReads>
where
	Handle: Into<Base<'a>> + Copy + Send,
{
	let shorteventids: Vec<_> = accessor
		.state_keys_with_shortids(base, event_type)
		.try_collect()
		.await?;

	let event_ids: Vec<_> = accessor
		.state_keys_with_ids(base, event_type)
		.try_collect()
		.await?;

	let shorteventids = shorteventids.stream().collect_sorted().await;
	let event_ids = event_ids.stream().collect_sorted().await;
	let state_keys = accessor
		.state_keys(base, event_type)
		.collect_sorted()
		.await;

	let pdus = accessor
		.state_type_pdus(base, event_type)
		.map(|pdu| owned_id(&pdu));

	let pdus = pdus.collect_sorted().await;

	Ok(TypeReads {
		shorteventids,
		event_ids,
		state_keys,
		pdus,
	})
}

async fn full_reads<'a, Handle>(accessor: &'a Service, base: Handle) -> Result<FullReads>
where
	Handle: Into<Base<'a>> + Copy + Send + 'a,
{
	let alice = user_id!("@alice:localhost");
	let shorteventids: Vec<_> = accessor
		.state_full_shorteventids(base)
		.try_collect()
		.await?;

	let keyed: Vec<_> = accessor
		.state_full_keyed(base)
		.try_collect()
		.await?;

	let of_alice_alone =
		accessor.state_full_event_ids_omitting_members(base, move |user_id| user_id != alice);

	let of_alice_alone = of_alice_alone.collect_sorted().await;
	let shorteventids = shorteventids.stream().collect_sorted().await;
	let event_ids = accessor
		.state_full_event_ids(base)
		.collect_sorted()
		.await;

	let keyed = keyed.stream().collect_sorted().await;
	let pdus = accessor
		.state_full_pdus(base)
		.map(|pdu| owned_id(&pdu));

	let pdus = pdus.collect_sorted().await;
	let full = accessor
		.state_full(base)
		.map(|(key, pdu)| (key, owned_id(&pdu)));

	let full = full.collect_sorted().await;

	Ok(FullReads {
		shorteventids,
		event_ids,
		of_alice_alone,
		keyed,
		pdus,
		full,
	})
}

fn keys(entries: Vec<Option<KeyedEntry>>) -> Vec<Option<TypeStateKey>> {
	entries
		.into_iter()
		.map(|entry| entry.map(at!(0)))
		.collect()
}

/// Saves a state of events that are not stored.
///
/// The events get their short IDs in the order given. Cells given in another order
/// than the state keeps let a test tell the state's order from the short IDs'.
async fn snapshot(services: &Services, cells: &[Cell<'_>]) -> Result<ShortStateHash> {
	cells
		.iter()
		.try_stream()
		.try_for_each(async |&(.., event_id)| {
			services
				.short
				.get_or_create_shorteventid(event_id)
				.map_ok(drop)
				.await
		})
		.await?;

	let state = cells
		.iter()
		.map(|&(event_type, state_key, event_id)| state_cell(event_type, state_key, event_id))
		.collect();

	save_room_state(services, room(), &state).await
}

fn room() -> &'static RoomId { room_id!("!reads:localhost") }
