#![cfg(test)]

use std::{fs::remove_dir_all, iter::once, path::PathBuf};

use futures::TryStreamExt;
use serde_json::json;
use tuwunel::{Args, Runtime, Server, async_run, async_start, async_stop};
use tuwunel_core::{
	Result,
	result::NotFound,
	ruma::{
		CanonicalJsonObject, EventId, OwnedEventId, RoomId, RoomVersionId, event_id, room_id,
	},
};
use tuwunel_database::serialize_key;
use tuwunel_service::Services;

const NUM_BUCKETS: u64 = 50;

struct DatabasePath(PathBuf);

impl Drop for DatabasePath {
	fn drop(&mut self) { remove_dir_all(&self.0).ok(); }
}

#[test]
fn auth_chain_is_distinct_and_caches_only_complete_walks() -> Result {
	let db_path = DatabasePath(Args::test_database_path("auth-chain-distinct"));

	let args = Args::maintenance_test(&db_path.0);

	let runtime = Runtime::new(Some(&args))?;
	let server = Server::new(Some(&args), Some(&runtime))?;
	let result = runtime.block_on(async {
		let services = async_start(&server).await?;
		let outcome = exercise(&services).await;
		let implied = exercise_implied_create(&services).await;
		let unreadable = exercise_unreadable_ancestor(&services).await;
		let shutdown = server.server.shutdown();

		drop(services);

		let run = async_run(&server).await;
		let stop = async_stop(&server).await;

		outcome
			.and(implied)
			.and(unreadable)
			.and(shutdown)
			.and(run)
			.and(stop)
	});

	drop(runtime);

	result
}

async fn exercise(services: &Services) -> Result {
	let room_id = room_id!("!auth-chain-distinct:localhost");
	let foreign_room_id = room_id!("!auth-chain-foreign:localhost");
	let left = event_id!("$left:localhost");
	let tail = event_id!("$tail:localhost");
	let torn = event_id!("$torn:localhost");
	let absent = event_id!("$absent:localhost");
	let stray = event_id!("$stray:localhost");
	let cross = event_id!("$cross:localhost");

	add_outlier(services, room_id, tail, &[])?;
	add_outlier(services, room_id, left, &[tail])?;
	add_outlier(services, room_id, torn, &[tail, absent])?;
	add_outlier(services, foreign_room_id, stray, &[])?;
	add_outlier(services, room_id, cross, &[stray])?;

	let left_short = services
		.short
		.get_or_create_shorteventid(left)
		.await?;

	let torn_short = services
		.short
		.get_or_create_shorteventid(torn)
		.await?;

	let cross_short = services
		.short
		.get_or_create_shorteventid(cross)
		.await?;

	let right = mint_distinct_bucket(services, room_id, tail, left_short).await?;

	let room_version = RoomVersionId::V6;
	let cache = services.db.get("authchainkey_authchain")?;
	let left_key = serialize_key([left_short].as_slice())?;
	let torn_key = serialize_key([torn_short].as_slice())?;
	let cross_key = serialize_key([cross_short].as_slice())?;

	let foreign_chain = walk(services, foreign_room_id, &room_version, once(left)).await?;

	assert!(foreign_chain.is_empty(), "foreign room walk yields nothing");
	assert!(cache.exists(&left_key).await.is_not_found());

	let torn_chain = walk(services, room_id, &room_version, once(torn)).await?;

	assert_eq!(torn_chain, [absent.to_owned(), tail.to_owned()]);
	assert!(cache.exists(&torn_key).await.is_not_found());

	let cross_chain = walk(services, room_id, &room_version, once(cross)).await?;

	assert_eq!(cross_chain, [stray.to_owned()]);
	assert!(cache.exists(&cross_key).await.is_not_found());

	let chain =
		walk(services, room_id, &room_version, [left, right.as_ref()].into_iter()).await?;

	assert_eq!(chain, [tail.to_owned()]);
	assert!(cache.exists(&left_key).await.is_ok(), "complete walk is memoized");

	let cached_chain =
		walk(services, room_id, &room_version, [left, right.as_ref()].into_iter()).await?;

	assert_eq!(cached_chain, [tail.to_owned()]);

	let tail_key = services
		.short
		.get_shorteventid(tail)
		.await?
		.to_be_bytes();

	let reverse = services.db.get("shorteventid_eventid")?;

	reverse.insert(&tail_key, b"\xff");
	let cached = walk(services, room_id, &room_version, once(left)).await;

	assert!(cached.is_err(), "cached walk skipped the unreadable ancestor");

	cache.remove(&left_key);
	assert!(cache.exists(&left_key).await.is_not_found());
	let cold = walk(services, room_id, &room_version, once(left)).await;

	assert!(cold.is_err(), "cold walk skipped the unreadable ancestor");
	reverse.insert(&tail_key, tail.as_bytes());

	Ok(())
}

/// Walks a room version 12 chain, whose create event is implied by the room ID.
///
/// The create event joins every other event's chain, is absent from its own,
/// stays withheld from a foreign-room starting event, and survives memoization.
async fn exercise_implied_create(services: &Services) -> Result {
	let room_id = room_id!("!authchainimpliedcreate");
	let foreign_room_id = room_id!("!authchainforeigncreate");
	let create = room_id.as_event_id()?;
	let power = event_id!("$power:localhost");
	let member = event_id!("$member:localhost");
	let stranger = event_id!("$stranger:localhost");

	add_outlier(services, room_id, &create, &[])?;
	add_outlier(services, room_id, power, &[])?;
	add_outlier(services, room_id, member, &[power])?;
	add_outlier(services, foreign_room_id, stranger, &[])?;

	let member_short = services
		.short
		.get_or_create_shorteventid(member)
		.await?;

	let stranger_short = services
		.short
		.get_or_create_shorteventid(stranger)
		.await?;

	let room_version = RoomVersionId::V12;
	let cache = services.db.get("authchainkey_authchain")?;
	let member_key = serialize_key([member_short].as_slice())?;
	let stranger_key = serialize_key([stranger_short].as_slice())?;
	let expected = [create.clone(), power.to_owned()];

	let create_chain = walk(services, room_id, &room_version, once(create.as_ref())).await?;

	assert!(create_chain.is_empty(), "the create event is absent from its own chain");

	let foreign_chain = walk(services, room_id, &room_version, once(stranger)).await?;

	assert!(foreign_chain.is_empty(), "a foreign event gains no implied create event");
	assert!(cache.exists(&stranger_key).await.is_not_found());

	let chain = walk(services, room_id, &room_version, once(member)).await?;

	assert_eq!(chain, expected, "the implied create event joins the chain");
	assert!(cache.exists(&member_key).await.is_ok(), "complete walk is memoized");

	let cached_chain = walk(services, room_id, &room_version, once(member)).await?;

	assert_eq!(cached_chain, expected, "the cached chain keeps the create event");

	Ok(())
}

/// Walks a chain holding an ancestor whose short ID cannot be read.
///
/// The chain state resolution reads fails on that ancestor instead of leaving
/// it out. The served chain omits only that ancestor, and neither is cached.
async fn exercise_unreadable_ancestor(services: &Services) -> Result {
	let room_id = room_id!("!auth-chain-unreadable:localhost");
	let readable = event_id!("$readable:localhost");
	let unreadable = event_id!("$unreadable:localhost");
	let root = event_id!("$root:localhost");

	add_outlier(services, room_id, readable, &[])?;
	add_outlier(services, room_id, unreadable, &[])?;
	add_outlier(services, room_id, root, &[readable, unreadable])?;

	let readable_short = services
		.short
		.get_or_create_shorteventid(readable)
		.await?;

	let root_short = services
		.short
		.get_or_create_shorteventid(root)
		.await?;

	services
		.db
		.get("eventid_shorteventid")?
		.insert(unreadable, b"bad");

	let room_version = RoomVersionId::V6;
	let cache = services.db.get("authchainkey_authchain")?;
	let root_key = serialize_key([root_short].as_slice())?;
	let resolved = walk(services, room_id, &room_version, once(root)).await;

	assert!(resolved.is_err(), "the resolution chain skipped the unreadable ancestor");

	let served = services
		.auth_chain
		.get_auth_chain(room_id, &room_version, once(root))
		.await?;

	assert_eq!(served, [readable_short], "the served chain lost more than the ancestor");
	assert!(cache.exists(&root_key).await.is_not_found());

	Ok(())
}

async fn walk<'a, I>(
	services: &'a Services,
	room_id: &'a RoomId,
	room_version: &'a RoomVersionId,
	starting_events: I,
) -> Result<Vec<OwnedEventId>>
where
	I: Iterator<Item = &'a EventId> + Clone + ExactSizeIterator + Send + 'a,
{
	services
		.auth_chain
		.event_ids_iter(room_id, room_version, starting_events)
		.try_collect()
		.await
		.map(sorted)
}

fn sorted(mut chain: Vec<OwnedEventId>) -> Vec<OwnedEventId> {
	chain.sort_unstable();
	chain
}

/// Mints right-side events until one lands outside the left bucket.
///
/// Separate buckets allow the convergent auth-chain walks to overlap;
/// concurrent allocations could collide them.
async fn mint_distinct_bucket(
	services: &Services,
	room_id: &RoomId,
	tail: &EventId,
	left_short: u64,
) -> Result<OwnedEventId> {
	for attempt in 0..NUM_BUCKETS {
		let right = OwnedEventId::try_from(format!("$right-{attempt}:localhost"))?;

		add_outlier(services, room_id, &right, &[tail])?;

		let right_short = services
			.short
			.get_or_create_shorteventid(&right)
			.await?;

		if right_short % NUM_BUCKETS != left_short % NUM_BUCKETS {
			return Ok(right);
		}
	}

	panic!("bucket separation must converge");
}

fn add_outlier(
	services: &Services,
	room_id: &RoomId,
	event_id: &EventId,
	auth_events: &[&EventId],
) -> Result {
	let pdu = json!({
		"auth_events": auth_events,
		"room_id": room_id,
	});

	let pdu: CanonicalJsonObject = serde_json::from_value(pdu)?;

	services.timeline.add_pdu_outlier(event_id, &pdu);

	Ok(())
}
