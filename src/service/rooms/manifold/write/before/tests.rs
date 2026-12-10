mod derived;
mod prev;
mod staging;

use futures::TryStreamExt;
use tuwunel_core::{Error, Result};
use tuwunel_matrix::{ShortEventId, TypeStateKey};

use super::{Before, Prev};
use crate::{
	Services,
	rooms::{
		manifold::{
			Service,
			tests::{
				oracle::{Edit, cell},
				writer::resolved,
			},
			write::side::GroupKind,
		},
		short::ShortStateHash,
		state::event_row::State as EventState,
	},
};

const EVENT_ROWS: &str = "shorteventid_shortstatehash";
const T: &str = "t";

/// Says what a test expects a staged before-state to hold.
///
/// A prev's record is expected only while the prev's row still names the
/// derived before-state.
struct Staging<'a> {
	kind: GroupKind,

	anchor: u64,

	changes: &'a [Edit],

	prev_to_record: Option<(ShortEventId, ShortStateHash)>,

	replaced: Option<ShortEventId>,

	case: &'a str,
}

fn assert_staged(
	before: &Result<Before>,
	Staging {
		kind,
		anchor,
		changes,
		prev_to_record,
		replaced,
		case,
	}: Staging<'_>,
) {
	let Ok(Before::Staged {
		grouped,
		prev_to_record: staged_prev_to_record,
		replaced: staged_replaced,
	}) = before
	else {
		panic!("{case}: a staged before-state, not {before:?}");
	};

	assert_eq!(grouped.kind, kind, "{case}: the version's group");
	assert_eq!(grouped.anchor, anchor, "{case}: the version's anchor");
	assert_eq!(grouped.changes(), changes, "{case}: the prepared rows");
	assert_eq!(*staged_prev_to_record, prev_to_record, "{case}: the prev's record");
	assert_eq!(*staged_replaced, replaced, "{case}: the event's replaced cell");
}

fn refused(result: &Result<Before>, message: &str) -> bool {
	matches!(result, Err(Error::InconsistentRoomState(refusal, _)) if *refusal == message)
}

fn prev_row(
	services: &Services,
	event: ShortEventId,
	before: ShortStateHash,
	after: Option<ShortStateHash>,
) {
	let row = EventState { before, after }.encode();

	services.db[EVENT_ROWS].insert(&event.to_be_bytes(), row);
}

fn prev(
	event: ShortEventId,
	state_key: &str,
	base: ShortStateHash,
	after: Option<ShortStateHash>,
) -> Prev {
	Prev {
		event,
		cell: cell(T, state_key),
		base,
		after,
	}
}

async fn full<Cells>(manifold: &Service, handle: u64) -> Result<Cells>
where
	Cells: Default + Extend<(TypeStateKey, ShortEventId)>,
{
	let version = resolved(manifold, handle).await?;

	manifold
		.version_full(&version)
		.try_collect()
		.await
}
