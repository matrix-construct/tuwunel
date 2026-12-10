//! A workload checks the store against its oracle after each step.

use futures::TryStreamExt;
use tuwunel_core::{Result, implement};

use super::{Workload, succeeded};
use crate::rooms::manifold::{meta::Kind, tests::writer::version};

/// Checks the store after a step.
///
/// Every version resolves and reads its full state, and the pointer moved from
/// `tail` only if a chain version was staged.
#[implement(Workload, generics = "<'a>", params = "<'a>")]
pub(super) async fn checked(&self, tail: u64, last: u64) {
	for handle in self.oracle.handles() {
		self.stored(handle).await;
	}

	self.pointer_matches_step(tail, last).await;
}

#[implement(Workload, generics = "<'a>", params = "<'a>")]
pub(super) async fn stored(&self, handle: u64) {
	let (manifold, at) = (&self.services.manifold, self.at);
	let expected = version(&self.oracle, handle);
	let resolved = manifold.resolve(handle).await;

	assert!(
		matches!(&resolved, Ok(Some(stored)) if *stored == expected),
		"{at}: {handle} resolves as {expected:?}, not {resolved:?}"
	);

	let full: Result<Vec<_>> = manifold
		.version_full(&expected)
		.try_collect()
		.await;

	assert_eq!(
		succeeded(full, format_args!("{at}: {handle}'s full read")),
		self.oracle.full(handle),
		"{at}: {handle}'s full state"
	);
}

/// Checks that the pointer names the chain's tail.
///
/// It rises past the step's first tail when the step staged a chain version,
/// and stays put otherwise.
#[implement(Workload, generics = "<'a>", params = "<'a>")]
async fn pointer_matches_step(&self, before: u64, last: u64) {
	let (at, oracle) = (self.at, &self.oracle);
	let pointer = self.pointer().await;
	let chained = oracle
		.handles()
		.filter(|&handle| handle > last)
		.any(|handle| oracle.kind(handle) == Kind::Chain);

	assert_eq!(pointer, self.tail(), "{at}: the pointer names the chain's tail");

	let moved_as_expected = match chained {
		| true => pointer > before,
		| false => pointer == before,
	};

	assert!(
		moved_as_expected,
		"{at}: the pointer moved from {before} to {pointer}, a chain stage {chained}"
	);
}

/// Checks the room's first version as a step checks the versions it mints.
///
/// The first version has no step of its own.
#[implement(Workload, generics = "<'a>", params = "<'a>")]
pub(super) async fn first_checked(&self) {
	let (at, first) = (self.at, self.tail());

	self.stored(first).await;

	assert_eq!(self.pointer().await, first, "{at}: the pointer names the first version");
}

#[implement(Workload, generics = "<'a>", params = "<'a>")]
async fn pointer(&self) -> u64 {
	let at = self.at;
	let pointer = self
		.services
		.state
		.get_room_shortstatehash(self.oracle.room_id())
		.await;

	succeeded(pointer, format_args!("{at}: the pointer's read"))
}
