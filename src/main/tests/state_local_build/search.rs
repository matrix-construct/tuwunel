//! Backfill indexes the events it places, and places none in a room whose
//! short id no longer matches the one it read before its checks.
//!
//! Deletion removes the room's short id and a later join gives it a new one;
//! backfill compares the id again once it holds the insertion lock.

use std::pin::pin;

use futures::StreamExt;
use tuwunel_core::{
	Result, async_noinline, err,
	ruma::{RoomId, UserId, events::room::member::MembershipState},
	utils::{IterStream, result::NotFound},
};
use tuwunel_database::SEP;
use tuwunel_matrix::pdu::RawPduId;
use tuwunel_service::{
	Services,
	rooms::{short::ShortRoomId, timeline::Backfilled},
};

use super::{
	backfill::ingest,
	helpers::{append_membership, sign_message},
	wait::waiting,
};

const INDEXED: &str = "backfilled prepend indexed";
const STALE: &str = "backfilled into a replaced room";

/// Backfill indexes a message's words in the write that places it.
///
/// No record is left for after the prepend, so the rows are there when it
/// returns.
// size firewall
#[async_noinline]
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn backfill_indexes_in_its_prepend<'a>(
	services: &'a Services,
	user_id: &'a UserId,
	room_id: &'a RoomId,
) -> Result {
	let (pdu, json) = sign_message(services, user_id, room_id, INDEXED).await?;
	let outcome = ingest(services, room_id, json).await?;
	let pdu_id = services
		.timeline
		.get_pdu_id(&pdu.event_id)
		.await?;

	assert_eq!(outcome, Backfilled::Prepended, "backfill did not prepend the message");
	assert!(matches!(pdu_id, RawPduId::Backfilled(_)), "the message was not backfilled");

	for word in ["backfilled", "prepend", "indexed"] {
		let indexed = services.db["tokenids"]
			.exists(&token_key(&pdu_id, word))
			.await
			.is_ok();

		assert!(indexed, "{word:?} was not indexed with the prepend");
	}

	Ok(())
}

/// Backfill places nothing in a room whose short id changed while it waited,
/// and room deletion waits for a holder of the insertion lock.
///
/// The short id is read before the policy check. Deletion removes the room's
/// mapping, and a later join maps the room to a new short id; the prepend
/// rechecks the mapping under the insertion lock, which deletion holds through
/// its sweeps.
// size firewall
#[async_noinline]
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn backfill_skips_a_replaced_room<'a>(
	services: &'a Services,
	user_id: &'a UserId,
	room_id: &'a RoomId,
	deleted: &'a RoomId,
) -> Result {
	let (pdu, json) = sign_message(services, user_id, room_id, STALE).await?;
	let old = services.short.get_shortroomid(room_id).await?;
	let pdus = &services.db["pduid_pdu"];
	let before = pdus.raw_count_prefix(&old.to_be_bytes()).await;
	let insert = services.timeline.mutex_insert.lock(room_id).await;
	let backfill = ingest(services, room_id, json);
	let backfill = pin!(backfill);
	let backfill = waiting(backfill)
		.await
		.ok_or_else(|| err!("backfill did not wait to insert"))?;

	services.short.delete_shortroomid(room_id).await?;

	let new = services
		.short
		.get_or_create_shortroomid(room_id)
		.await?;

	drop(insert);

	let outcome = backfill.await?;
	let placed = services.timeline.get_pdu_id(&pdu.event_id).await;

	assert_eq!(outcome, Backfilled::Skipped, "backfill placed the event in a replaced room");
	assert!(placed.is_not_found(), "the event was mapped: {placed:?}");
	assert_eq!(
		pdus.raw_count_prefix(&old.to_be_bytes()).await,
		before,
		"a row went to the old id"
	);

	assert_eq!(pdus.raw_count_prefix(&new.to_be_bytes()).await, 0, "a row went to the new id");
	assert!(unindexed(services, old, STALE).await, "words went to the old id");
	assert!(unindexed(services, new, STALE).await, "words went to the new id");

	append_membership(services, user_id, deleted, user_id, MembershipState::Leave).await?;

	let insert = services.timeline.mutex_insert.lock(deleted).await;
	let state_lock = services.state.mutex.lock(deleted).await;
	let deletion = services
		.delete
		.delete_room(deleted, false, state_lock);

	let deletion = pin!(deletion);
	let deletion = waiting(deletion)
		.await
		.ok_or_else(|| err!("room deletion did not wait for the insertion lock"))?;

	drop(insert);
	deletion.await?;

	Ok(())
}

fn token_key(pdu_id: &RawPduId, word: &str) -> Vec<u8> {
	let shortroomid = ShortRoomId::from_be_bytes(pdu_id.shortroomid());

	word_prefix(shortroomid, word)
		.into_iter()
		.chain(pdu_id.as_bytes().iter().copied())
		.collect()
}

#[tracing::instrument(level = "debug", skip_all)]
async fn unindexed(services: &Services, shortroomid: ShortRoomId, body: &str) -> bool {
	let rows = body.split(' ').stream().then(async |word| {
		services.db["tokenids"]
			.raw_count_prefix(&word_prefix(shortroomid, word))
			.await
	});

	rows.all(async |count| count == 0).await
}

/// The key prefix of `word`'s index rows in the room with `shortroomid`.
///
/// The trailing separator makes it an exact-word prefix.
fn word_prefix(shortroomid: ShortRoomId, word: &str) -> Vec<u8> {
	shortroomid
		.to_be_bytes()
		.into_iter()
		.chain(word.to_lowercase().bytes())
		.chain([SEP])
		.collect()
}
