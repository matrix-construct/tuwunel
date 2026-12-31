//! Tests the state accessor's by-handle reads over seeded snapshots.
//!
//! A snapshot holds short IDs alone, so a test that deletes a reverse mapping
//! after saving one tells an entry's presence apart from whether its IDs
//! resolve.

mod complete;

use std::sync::Arc;

use futures::{
	StreamExt, TryFutureExt, TryStreamExt,
	future::{try_join, try_join3},
};
use ruma::{
	CanonicalJsonObject, EventId, OwnedEventId, RoomId, UserId, event_id,
	events::{StateEventType, room::member::MembershipState},
	room_id, user_id,
};
use tuwunel_core::{
	Error, Result, at,
	config::Figment,
	utils::{IterStream, result::NotFound, stream::Tools},
};
use tuwunel_database::serialize_key;
use tuwunel_matrix::{EventTypeExt, StateKey, TypeStateKey};

use super::{KeyedEntry, batches};
use crate::{
	Services,
	rooms::{
		manifold::{
			key::{MainKey, Position, SideKey},
			tests::{collected, damage_checked, oracle::cell},
		},
		short::{ShortEventId, ShortStateHash, ShortStateKey},
		state_accessor::{Base, Route, Service},
		state_compressor::{CompressedState, compress_state_event},
	},
	test_utils::{
		compress_state, failed_read, fixture, mixed_fixture, owned_id, save_legacy_room_state,
		unmap_event, unmap_key,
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

// Sorted, since the two stores order a state's cells differently.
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

// The cells of the mixed-route room's states, and one no state ever held.
const MIXED_CELLS: [(&str, &str); 10] = [
	("m.room.create", ""),
	("m.room.member", "@alice:localhost"),
	("m.room.member", "@bob:localhost"),
	("m.room.member", "@carol:localhost"),
	("m.room.history_visibility", ""),
	("m.room.topic", ""),
	("m.room.name", ""),
	("org.example.cell", "a"),
	("org.example.cell", "aa"),
	("m.room.tombstone", ""),
];

/// A handle no snapshot is saved under.
const UNSAVED: ShortStateHash = 1 << 40;

#[tokio::test]
async fn contains_reads_one_cell() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let accessor = &services.state_accessor;
	let (create, topic, name) =
		(StateEventType::RoomCreate, StateEventType::RoomTopic, StateEventType::RoomName);

	let shortstatehash = snapshot(services, &[(&create, "", event_id!("$create"))]).await?;

	services
		.short
		.get_or_create_shortstatekey(&topic, "")
		.await?;

	let never_interned = services.short.get_shortstatekey(&name, "").await;

	assert!(
		never_interned
			.as_ref()
			.is_err_and(Error::is_not_found),
		"the name's key was interned"
	);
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
		"an interned key without a cell is present"
	);

	assert!(
		!accessor
			.state_contains(shortstatehash, &name, "")
			.await,
		"a key never interned is present"
	);

	assert!(
		!accessor
			.state_contains(UNSAVED, &create, "")
			.await,
		"an unsaved snapshot holds a cell"
	);

	Ok(())
}

/// A handle that names no state is an error for every tuple, whether or not its
/// state key was ever registered.
///
/// Read as a state without the tuple, it would show a joined user as gone.
#[tokio::test]
async fn a_handle_naming_no_state_is_an_error_for_every_key() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let accessor = &services.state_accessor;
	let kind = &StateEventType::RoomMember;
	let (registered, unregistered) = (user_id!("@known:localhost"), user_id!("@new:localhost"));
	let nowhere: ShortStateHash = u64::MAX;

	services
		.short
		.get_or_create_shortstatekey(kind, registered.as_str())
		.await?;

	for user_id in [registered, unregistered] {
		let membership = accessor
			.try_user_membership(nowhere, user_id)
			.await;

		let found = accessor
			.state_get_shortid(nowhere, kind, user_id.as_str())
			.await;

		assert!(membership.is_err(), "{user_id} has a membership in no state: {membership:?}");
		assert!(
			found.is_err_and(|error| !error.is_not_found()),
			"{user_id} is merely absent from no state"
		);
	}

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
	let (create, unmapped, a, b) =
		(event_id!("$create"), event_id!("$unmapped"), event_id!("$a"), event_id!("$b"));

	let cells = [
		(&StateEventType::RoomCreate, "", create),
		(&StateEventType::RoomTopic, "", unmapped),
		(&member, "@a:localhost", a),
		(&member, "@b:localhost", b),
	];

	let shortstatehash = snapshot(services, &cells).await?;

	unmap_event(services, unmapped).await?;
	unmap_key(services, &member, "@b:localhost").await?;

	let entries: Vec<_> = accessor
		.state_full_shortids(shortstatehash)
		.map_ok(at!(1))
		.try_collect()
		.await?;

	let shorteventids: Vec<_> = accessor
		.state_full_shorteventids(shortstatehash)
		.try_collect()
		.await?;

	let event_ids: Vec<_> = accessor
		.state_full_event_ids(shortstatehash)
		.collect()
		.await;

	assert_eq!(entries.len(), 4, "the snapshot holds four entries");
	assert_eq!(shorteventids, entries, "the short event IDs are not every entry's, in order");
	assert_eq!(
		event_ids,
		[create, a, b].map(ToOwned::to_owned),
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
	let (joiner, hero) = (user_id!("@joiner:localhost"), user_id!("@hero:localhost"));
	let (create, joined) = (event_id!("$create"), event_id!("$joiner"));
	let (heroic, gone) = (event_id!("$hero"), event_id!("$gone"));
	let (bad, twin) = (event_id!("$bad"), event_id!("$twin"));

	// Keys intern in this order, so the unresolvable `@gone` precedes `@other`.
	let cells = [
		(&StateEventType::RoomCreate, "", create),
		(&member, joiner.as_str(), joined),
		(&member, hero.as_str(), heroic),
		(&member, "@gone:localhost", gone),
		(&member, "@other:localhost", event_id!("$other")),
		(&member, "not-a-user", bad),
		(&StateEventType::RoomTopic, "", event_id!("$unmapped")),
		(&member, "@twin:localhost", twin),
		(&member, "@twin2:localhost", twin),
		(&pinned, "", twin),
	];

	let shortstatehash = snapshot(services, &cells).await?;

	unmap_key(services, &member, "@gone:localhost").await?;
	unmap_key(services, &pinned, "").await?;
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
		[bad, create, gone, heroic, joined, twin].map(ToOwned::to_owned),
		"the read is not every resolvable event less one occurrence per omitted member"
	);

	assert_eq!(retained_all, every, "omitting no member is not the key-less read");

	Ok(())
}

#[tokio::test]
async fn keyed_reads_keep_an_unresolved_key() -> Result {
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

	unmap_key(services, &member, "@a:localhost").await?;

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

	let (create_key, topic_key) = (create.with_state_key(""), topic.with_state_key(""));

	assert_eq!(
		full,
		[
			(Some(create_key), short_create),
			(Some(topic_key.clone()), short_t2),
			(None, short_a)
		],
		"the entries are not every one beside its key, in snapshot order"
	);

	assert!(
		matches!(unsaved.as_slice(), [Err(_)]),
		"an unsaved snapshot is not one error: {unsaved:?}"
	);

	assert_eq!(
		added,
		[(Some(topic_key), short_t2), (None, short_a)],
		"the added entries are not the topic and the unresolved member"
	);

	Ok(())
}

#[tokio::test]
async fn batches_resume_past_each_boundary() {
	let entries: [(ShortStateKey, ShortEventId); 5] = [(1, 10), (2, 9), (3, 8), (4, 7), (5, 6)];

	let (all, first_four) = (compressed(&entries), compressed(&entries[..4]));
	let uneven: Vec<_> = batches(all, 2).collect().await;
	let even: Vec<_> = batches(first_four, 2).collect().await;
	let lens: Vec<_> = uneven.iter().map(Vec::len).collect();

	assert_eq!(lens, [2, 2, 1], "the batches are not two, two and one entries");
	assert_eq!(uneven.concat(), entries, "the batches are not every entry once, in order");
	assert_eq!(even.concat(), entries[..4], "a last full batch is not the end");
}

#[tokio::test]
async fn point_reads_route_by_meta_row() -> Result {
	let Some((fixture, mixed)) = mixed_fixture().await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let accessor = &services.state_accessor;
	let alice = user_id!("@alice:localhost");
	let users = [
		alice,
		user_id!("@bob:localhost"),
		user_id!("@carol:localhost"),
		user_id!("@dave:localhost"),
	];

	for (legacy, manifold) in mixed.legacy.into_iter().zip(mixed.manifold) {
		let route = &accessor.route(manifold).await?;

		assert!(matches!(route, Route::Manifold(_)), "{manifold} routes to the manifold");

		for (event_type, state_key) in MIXED_CELLS {
			let cell = (&event_type.into(), state_key);
			let expected = cell_reads(accessor, legacy, cell).await?;
			let by_handle = cell_reads(accessor, manifold, cell).await;
			let by_route = cell_reads(accessor, route, cell).await;

			assert!(
				by_handle
					.as_ref()
					.is_ok_and(|reads| reads.eq(&expected)),
				"{event_type} {state_key:?} at {manifold}: {by_handle:?}, not {expected:?}"
			);

			assert!(
				by_route
					.as_ref()
					.is_ok_and(|reads| reads.eq(&expected)),
				"{event_type} {state_key:?} on the route of {manifold}: {by_route:?}"
			);
		}

		for user_id in users {
			let expected = member_reads(accessor, legacy, user_id).await?;
			let by_handle = member_reads(accessor, manifold, user_id).await?;
			let by_route = member_reads(accessor, route, user_id).await?;

			assert_eq!(by_handle, expected, "{user_id} at {manifold}");
			assert_eq!(by_route, expected, "{user_id} on the route of {manifold}");
		}

		let expected = accessor.try_history_visibility(legacy).await?;
		let visibilities = [
			accessor.try_history_visibility(manifold).await?,
			accessor.try_history_visibility(route).await?,
			accessor.history_visibility(manifold).await,
			accessor.history_visibility(route).await,
		];

		assert!(
			visibilities
				.iter()
				.all(|visibility| visibility.eq(&expected)),
			"{manifold} answered {visibilities:?}, not {expected:?}"
		);
	}

	let absent = [
		("m.room.member", "@carol:localhost"),
		("m.room.name", ""),
		("m.room.tombstone", ""),
	];

	for (event_type, state_key) in absent {
		for base in [mixed.legacy[0], mixed.manifold[0]] {
			let reads = cell_reads(accessor, base, (&event_type.into(), state_key)).await?;

			assert_eq!(
				reads,
				CellReads::default(),
				"{event_type} {state_key:?} is not at {base}"
			);
		}
	}

	let first = mixed.manifold[0];
	let route = &accessor.route(first).await?;
	let by_handle = accessor
		.resolutions(accessor.user_was_joined(first, alice))
		.await;

	let by_route = accessor
		.resolutions(accessor.user_was_joined(route, alice))
		.await;

	assert_eq!(by_handle, (1, true), "a read by handle resolves it once, at its root");
	assert_eq!(by_route, (0, true), "a read by route resolves nothing");

	Ok(())
}

#[tokio::test]
async fn a_failed_route_fails_the_read() -> Result {
	let Some((fixture, mixed)) = mixed_fixture().await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let accessor = &services.state_accessor;
	let (legacy, manifold) = (mixed.legacy[1], mixed.manifold[1]);
	let create = StateEventType::RoomCreate;
	let (legacy_route, manifold_route) =
		try_join(accessor.route(legacy), accessor.route(manifold)).await?;

	let created = services
		.short
		.get_shorteventid(event_id!("$create"))
		.await?;

	services.manifold.meta_read.fail();

	for handle in [legacy, manifold] {
		let read = accessor
			.state_get_shortid(handle, &create, "")
			.await;

		let refused = read
			.as_ref()
			.is_err_and(|error| error.to_string().eq(&failed_read().to_string()));

		assert!(refused, "{handle} answered {read:?} without its route");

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

	for route in [&legacy_route, &manifold_route] {
		let read = accessor
			.state_get_shortid(route, &create, "")
			.await;

		let full: Vec<_> = accessor.state_full_keyed(route).collect().await;
		let cells = full.iter().filter(|entry| entry.is_ok()).count();

		assert!(
			read.as_ref().is_ok_and(|read| read.eq(&created)),
			"a read on {route:?} resolved it again: {read:?}"
		);

		assert_eq!(cells, 7, "a full read on {route:?} resolved it again: {full:?}");
	}

	Ok(())
}

#[tokio::test]
async fn type_reads_route_by_meta_row() -> Result {
	let Some((fixture, mixed)) = mixed_fixture().await? else {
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

	for (legacy, manifold) in mixed.legacy.into_iter().zip(mixed.manifold) {
		let route = &accessor.route(manifold).await?;

		for event_type in &event_types {
			let expected = type_reads(accessor, legacy, event_type).await?;
			let by_handle = type_reads(accessor, manifold, event_type).await?;
			let by_route = type_reads(accessor, route, event_type).await?;

			assert_eq!(by_handle, expected, "{event_type} at {manifold}");
			assert_eq!(by_route, expected, "{event_type} on the route of {manifold}");
		}
	}

	let first = mixed.manifold[0];
	let route = &accessor.route(first).await?;
	let by_handle = accessor.state_type_pdus(first, &member).count();
	let by_route = accessor.state_type_pdus(route, &member).count();

	assert_eq!(
		accessor.resolutions(by_handle).await,
		(1, 2),
		"a type read resolves its handle once, and the first state holds two members"
	);

	assert_eq!(
		accessor.resolutions(by_route).await,
		(0, 2),
		"a type read by route resolves nothing"
	);

	Ok(())
}

#[tokio::test]
async fn full_reads_route_by_meta_row() -> Result {
	let Some((fixture, mixed)) = mixed_fixture().await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let accessor = &services.state_accessor;

	for (legacy, manifold) in mixed.legacy.into_iter().zip(mixed.manifold) {
		let route = &accessor.route(manifold).await?;
		let expected = full_reads(accessor, legacy).await?;
		let by_handle = full_reads(accessor, manifold).await?;
		let by_route = full_reads(accessor, route).await?;

		assert_eq!(expected.full.len(), 7, "the snapshot {legacy} lost a cell");
		assert_eq!(by_handle, expected, "the state at {manifold}");
		assert_eq!(by_route, expected, "the state on the route of {manifold}");
	}

	let retained = accessor
		.state_full_event_ids_omitting_members(mixed.manifold[0], |_| true)
		.count();

	assert_eq!(
		accessor.resolutions(retained).await,
		(1, 5),
		"the omitting read resolves its handle once for both of its reads"
	);

	Ok(())
}

#[tokio::test]
async fn a_damaged_manifold_cell_is_its_own_error() -> Result {
	let Some((fixture, mixed)) = mixed_fixture().await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let accessor = &services.state_accessor;
	let [chain, _, side] = mixed.manifold;
	let (topic, custom) = (StateEventType::RoomTopic, StateEventType::from("org.example.cell"));
	let long: MainKey<'_> = (&mixed.room_id, "org.example.cell", "aa", Position(chain));
	let retopic: SideKey<'_> = (&mixed.room_id, side, "m.room.topic", "", Position(side));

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
		.map(|entry| entry.and_then(at!(0)))
		.collect()
}

async fn snapshot(services: &Services, cells: &[Cell<'_>]) -> Result<ShortStateHash> {
	let state: CompressedState = cells
		.iter()
		.copied()
		.stream()
		.then(|(event_type, state_key, event_id)| {
			compress_state(services, event_type, state_key, event_id)
		})
		.collect()
		.await;

	save_legacy_room_state(services, room(), Arc::new(state)).await
}

fn compressed(entries: &[(ShortStateKey, ShortEventId)]) -> Arc<CompressedState> {
	let state = entries
		.iter()
		.map(|&(shortstatekey, shorteventid)| compress_state_event(shortstatekey, shorteventid))
		.collect();

	Arc::new(state)
}

fn room() -> &'static RoomId { room_id!("!reads:localhost") }
