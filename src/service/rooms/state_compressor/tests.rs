use std::sync::Arc;

use ruma::room_id;
use tuwunel_core::{
	Result,
	config::Figment,
	utils::{calculate_hash, result::NotFound},
};

use super::{
	CompressedState, CompressedStateEvent, Delta, ShortStateInfo, compress_state_event,
	state_diff,
};
use crate::test_utils::fixture;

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
