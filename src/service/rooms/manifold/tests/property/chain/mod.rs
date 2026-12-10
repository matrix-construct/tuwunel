//! A step that draws a chain write sets a cell.
//!
//! It mirrors its intended edit into the oracle at the handle it predicts, and
//! checks the prepared rows against the oracle's before staging them.

use std::sync::Arc;

use tuwunel_core::{Result, implement};
use tuwunel_matrix::{ShortEventId, TypeStateKey};

use super::{META, Step, Workload, succeeded};
use crate::{
	Services,
	rooms::{
		manifold::{
			Chained, Handles, Prepared, Staged,
			key::key_buf,
			tests::{
				oracle::Oracle,
				writer::{chain_of, executed},
			},
		},
		state::RoomMutexGuard,
	},
	test_utils::{WatchedRow, one_write},
};

/// Sets one event's cell on the chain.
///
/// A room without state takes the event as its first version.
#[implement(Workload, generics = "<'a>", params = "<'a>")]
pub(super) async fn cell(self, cell: TypeStateKey, event: ShortEventId) -> Self {
	let (services, at) = (self.services, self.at);
	let room_id = self.oracle.room_id().to_owned();
	let position = self.next();

	let oracle = chain_of(self.oracle, position, &[(cell.clone(), Some(event))]);
	let state_lock = services.state.mutex.lock(&room_id).await;
	let (kind, state_key) = &cell;
	let prepared = services
		.manifold
		.prepare_cell(&room_id, kind, state_key, event)
		.await;

	let chained = chained(prepared, &oracle, position, at);
	let handles = committed(services, at, [chained], &state_lock).await;

	drop(state_lock);

	assert_eq!(handles[..], [position], "{at}: the cell is staged at {position}");

	Self { oracle, ..self }
}

/// Stages chain versions and commits them while a probe checks that the first
/// version's count is held.
///
/// The count is let go once the write is visible, and then retires.
async fn committed<Versions>(
	services: &Arc<Services>,
	at: Step,
	versions: Versions,
	state_lock: &RoomMutexGuard,
) -> Handles
where
	Versions: IntoIterator<Item = Chained, IntoIter: Send> + Send,
{
	let staged = services
		.manifold
		.stage_chain(services.db.txn(), versions, state_lock)
		.await;

	let (txn, Staged { handles, count }) = succeeded(staged, format_args!("{at}: the stage"));
	let first = handles[0];
	let rows: [WatchedRow; 1] = [(META, key_buf(first))];
	let held = one_write(services, &rows, executed(txn), move |services| {
		!services.globals.count_retired(first)
	})
	.await;

	assert!(
		matches!(held.as_deref(), Ok([Some(true)])),
		"{at}: {first}'s count is held until its write commits: {held:?}"
	);

	drop(count);

	assert!(
		services.globals.count_retired(first),
		"{at}: {first}'s count retires once let go"
	);

	handles
}

fn chained(prepared: Result<Prepared>, oracle: &Oracle, position: u64, at: Step) -> Chained {
	match prepared {
		| Ok(Prepared::New(chained)) if chained.changes() == oracle.rows(position) => *chained,
		| prepared => panic!("{at}: a version prepares its rows at {position}: {prepared:?}"),
	}
}
