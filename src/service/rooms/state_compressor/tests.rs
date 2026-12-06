use std::sync::Arc;

use tuwunel_core::Result;

use super::{
	CompressedState, CompressedStateEvent, Delta, ShortStateInfo, compress_state_event,
	state_diff,
};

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
