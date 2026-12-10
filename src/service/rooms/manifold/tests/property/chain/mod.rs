//! A step that draws a chain write sets a cell.
//!
//! It mirrors its intended edit into the oracle at the handle it predicts, and
//! checks the prepared rows against the oracle's before staging them.

use std::sync::Arc;

use tuwunel_core::{Result, implement};
use tuwunel_database::Txn;
use tuwunel_matrix::{ShortEventId, TypeStateKey};

use super::{META, Record, Step, Workload, succeeded};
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

/// Sets one event's cell on the chain, the event's row recording the tail and
/// the new version in the same write.
///
/// A room without state takes the event as its first version, and the event
/// keeps no row, as the create event.
#[implement(Workload, generics = "<'a>", params = "<'a>")]
pub(super) async fn cell(self, cell: TypeStateKey, event: ShortEventId) -> Self {
	let (services, at) = (self.services, self.at);
	let room_id = self.oracle.room_id().to_owned();
	let tail = self.oracle.chain_at(u64::MAX);
	let position = self.next();
	let record = tail.map(|before| Record {
		writer: "a cell's",
		event,
		cell: cell.clone(),
		before,
		after: position,
	});

	let oracle = chain_of(self.oracle, position, &[(cell.clone(), Some(event))]);
	let state_lock = services.state.mutex.lock(&room_id).await;
	let (kind, state_key) = &cell;
	let prepared = services
		.manifold
		.prepare_cell(&room_id, kind, state_key, event)
		.await;

	let chained = chained(prepared, &oracle, position, at);
	let handles = committed(services, at, [chained], record.as_ref(), &state_lock).await;

	drop(state_lock);

	assert_eq!(handles[..], [position], "{at}: the cell is staged at {position}");

	Self { oracle, ..self }.recorded_by(record)
}

/// Stages chain versions with an event's row, if any, and commits them while a
/// probe checks that the first version's count is held.
///
/// The count is let go once the write is visible, and then retires.
async fn committed<Versions>(
	services: &Arc<Services>,
	at: Step,
	versions: Versions,
	record: Option<&Record>,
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
	let txn = record
		.into_iter()
		.fold(txn, |txn, record| event_row(services, record, txn));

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

fn event_row(services: &Services, record: &Record, txn: Txn) -> Txn {
	let Record { event, before, after, .. } = *record;

	services
		.state
		.stage_event_state(txn, event, before, Some(after))
}

fn chained(prepared: Result<Prepared>, oracle: &Oracle, position: u64, at: Step) -> Chained {
	match prepared {
		| Ok(Prepared::New(chained)) if chained.changes() == oracle.rows(position) => *chained,
		| prepared => panic!("{at}: a version prepares its rows at {position}: {prepared:?}"),
	}
}
