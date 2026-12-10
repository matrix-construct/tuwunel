mod derived;
mod prev;
mod staging;

use futures::TryStreamExt;
use ruma::{events::StateEventType, room_id};
use tuwunel_core::{Error, Result, config::Figment};
use tuwunel_matrix::{ShortEventId, TypeStateKey};

use super::{Before, Prev};
use crate::{
	Services,
	rooms::{
		manifold::{
			Prepared, Service,
			tests::{
				oracle::{Edit, cell},
				writer::resolved,
			},
			write::side::GroupKind,
		},
		short::ShortStateHash,
		state::event_row::State as EventState,
	},
	test_utils::fixture,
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

/// A room's first state, its create event's cell, is one chain version the
/// room's pointer names, and the create event keeps no row.
///
/// The create event's children derive their state instead of reading a row.
#[tokio::test]
async fn genesis_writes_one_version_and_no_event_row() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let manifold = &services.manifold;
	let room_id = room_id!("!c:x");
	let state_lock = services.state.mutex.lock(room_id).await;
	let prepared = manifold
		.prepare_cell(room_id, &StateEventType::RoomCreate, "", 70)
		.await?;

	let Prepared::New(chained) = prepared else {
		panic!("a room without state takes the create event as its first version");
	};

	let (txn, staged) = manifold
		.stage_chain(services.db.txn(), [*chained], &state_lock)
		.await?;

	txn.execute();
	drop(state_lock);

	let [genesis] = staged.handles[..] else {
		panic!("genesis stages one version: {:?}", staged.handles);
	};

	drop(staged);

	let held: Vec<_> = full(manifold, genesis).await?;
	let pointer = services
		.state
		.get_room_shortstatehash(room_id)
		.await?;

	assert_eq!(held, [(cell("m.room.create", ""), 70)], "{genesis} holds the create's cell");
	assert_eq!(pointer, genesis, "the room's pointer names {genesis}");

	let row = services.state.get_event_state(70).await;

	assert!(row.as_ref().is_err_and(Error::is_not_found), "the create event keeps no row");

	Ok(())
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
