use std::sync::Arc;

use futures::TryStreamExt;
use ruma::{EventId, OwnedEventId, event_id, events::StateEventType, room_id};
use tuwunel_core::{
	Result,
	config::Figment,
	utils::{IterStream, calculate_hash, result::NotFound},
};
use tuwunel_matrix::{EventTypeExt, room::state::resolution::StateMap};

use super::{
	CompressedState, CompressedStateEvent, Delta, ShortStateInfo, compress_state_event,
	parse_compressed_state_event, state_diff,
};
use crate::{
	Services,
	test_utils::{fixture, unmap_key},
};

/// A short state hash naming no stored snapshot.
const UNSTORED: u64 = 9999;

/// A delta too large to layer on its parent folds into the parent's layer.
///
/// An entry it removes that the parent added cancels, as does one it adds that
/// the parent removed; the rest join the layer. The fixture's parent is the
/// root, so the folded row has no parent.
#[test]
fn a_large_delta_folds_into_its_parents_layer() -> Result {
	let [unset, kept, restored, removed, added] =
		[1, 2, 3, 4, 5].map(|event| compress_state_event(1, event));

	let parent = layer(7, [unset, kept], [restored]);
	let delta = Delta {
		added: Arc::new([restored, added].into()),
		removed: Arc::new([unset, removed].into()),
		diff_to_sibling: 2,
	};

	let diff = state_diff(delta, &[parent])?;

	assert_eq!(diff.parent, None, "the parent's place taken");
	assert!(
		diff.added.iter().copied().eq([kept, added]),
		"its addition and the parent's kept one"
	);

	assert!(diff.removed.iter().copied().eq([removed]), "its removal the parent never added");

	Ok(())
}

/// A delta small against its parent's layer layers on the parent as it is.
///
/// Its row names the parent's hash and holds only its own entry.
#[test]
fn a_small_delta_layers_on_its_parent() -> Result {
	let parents_entries = [1, 2, 3, 4, 5].map(|event| compress_state_event(1, event));
	let added = compress_state_event(1, 6);
	let parent = layer(7, parents_entries, []);
	let delta = Delta {
		added: Arc::new([added].into()),
		removed: Arc::new(CompressedState::new()),
		diff_to_sibling: 2,
	};

	let diff = state_diff(delta, &[parent])?;

	assert_eq!(diff.parent, Some(7), "on its parent");
	assert!(diff.added.iter().copied().eq([added]), "its addition alone");
	assert!(diff.removed.is_empty(), "nothing removed");

	Ok(())
}

/// A room pointer that does not decode refuses the next snapshot instead of
/// reading as a room without state.
///
/// Read as absent, the whole state would be stored as a root delta and
/// reported added, so every member would replay.
#[tokio::test]
async fn a_snapshot_over_an_unreadable_pointer_is_refused() -> Result {
	refuses_snapshot(b"bad").await
}

/// A room whose current snapshot's chain cannot be read refuses the next one.
///
/// The pointer decodes to a short state hash whose snapshot was never stored.
#[tokio::test]
async fn a_snapshot_over_an_unreadable_previous_chain_is_refused() -> Result {
	refuses_snapshot(&UNSTORED.to_be_bytes()).await
}

/// Compressing a state map interns the keys and events it names, each entry
/// keeping its own pair.
///
/// One key and its event have short IDs beforehand; the other pairs do not.
#[tokio::test]
async fn a_state_map_compresses_with_its_keys_interned() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let custom = &StateEventType::from("org.example.new");
	let state: StateMap<OwnedEventId> = [
		(StateEventType::RoomCreate.with_state_key(""), event_id!("$create").to_owned()),
		(custom.with_state_key("k"), event_id!("$first").to_owned()),
		(custom.with_state_key("l"), event_id!("$second").to_owned()),
	]
	.into();

	compressed(services, custom, "l", event_id!("$second")).await?;

	let compress = async || {
		services
			.state_compressor
			.compress_state_map(&state)
			.await
	};

	let compressed = compress().await?;

	assert_eq!(compressed.len(), 3, "an entry without short IDs was left out");

	let expected: CompressedState = state
		.iter()
		.try_stream()
		.and_then(async |((event_type, state_key), event_id)| {
			let shortstatekey = services
				.short
				.get_shortstatekey(event_type, state_key)
				.await?;

			let shorteventid = services.short.get_shorteventid(event_id).await?;

			Ok(compress_state_event(shortstatekey, shorteventid))
		})
		.try_collect()
		.await?;

	assert_eq!(*compressed, expected, "an entry does not pair its own key and event");
	assert_eq!(compress().await?, compressed, "a second pass interned other IDs");

	Ok(())
}

async fn compressed(
	services: &Services,
	event_type: &StateEventType,
	state_key: &str,
	event_id: &EventId,
) -> Result<CompressedStateEvent> {
	let shortstatekey = services
		.short
		.get_or_create_shortstatekey(event_type, state_key)
		.await?;

	services
		.state_compressor
		.compress_state_event(shortstatekey, event_id)
		.await
}

/// A delta's cells read as changes by their keys, in the delta's order.
///
/// A cell whose key does not resolve fails the read, and is not left out.
#[tokio::test]
async fn added_changes_refuses_a_key_that_does_not_resolve() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (name, topic) = (&StateEventType::RoomName, &StateEventType::RoomTopic);
	let named = compressed(services, name, "", event_id!("$name")).await?;
	let titled = compressed(services, topic, "", event_id!("$topic")).await?;
	let added: CompressedState = [named, titled].into();
	let changes = async || {
		services
			.state_compressor
			.added_changes(&added)
			.try_collect::<Vec<_>>()
			.await
	};

	let expected = [
		(name.with_state_key(""), Some(parse_compressed_state_event(named).1)),
		(topic.with_state_key(""), Some(parse_compressed_state_event(titled).1)),
	];

	assert_eq!(changes().await?, expected, "a change does not pair its cell's key and event");

	unmap_key(services, topic, "").await?;

	assert!(changes().await.is_err(), "a cell whose key does not resolve was left out");

	Ok(())
}

fn layer<const A: usize, const R: usize>(
	shortstatehash: u64,
	added: [CompressedStateEvent; A],
	removed: [CompressedStateEvent; R],
) -> ShortStateInfo {
	let added: Arc<CompressedState> = Arc::new(added.into());

	ShortStateInfo {
		shortstatehash,
		full_state: added.clone(),
		added,
		removed: Arc::new(removed.into()),
	}
}

/// Points a room at `pointer` and saves a snapshot over it, which must fail with
/// the first error met reading the room's pointer or its previous snapshot chain.
///
/// A new snapshot's delta is keyed by a fresh count, so an unmoved counter shows
/// that no delta was written.
async fn refuses_snapshot(pointer: &[u8]) -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!damaged:localhost");
	let state: CompressedState = [compress_state_event(1, 2)].into();
	let digest = calculate_hash(state.iter().map(CompressedStateEvent::as_slice));

	services.db["roomid_shortstatehash"].insert(room.as_bytes(), pointer);

	let count = services.globals.current_count();
	let saved = services
		.state_compressor
		.save_state(room, Arc::new(state))
		.await;

	let mapping = services.short.get_shortstatehash(&digest).await;
	let unreadable = match services.state.get_room_shortstatehash(room).await {
		| Ok(previous) => services
			.state_compressor
			.load_shortstatehash_info(previous)
			.await
			.map(drop)
			.expect_err("the chain must be unreadable"),
		| Err(error) => error,
	};

	let refused = saved
		.map(drop)
		.expect_err("the snapshot must be refused");

	assert_eq!(refused.to_string(), unreadable.to_string(), "the read's error");
	assert!(mapping.is_missing(), "with no mapping");
	assert_eq!(services.globals.current_count(), count, "nor a delta's identifier");

	Ok(())
}
