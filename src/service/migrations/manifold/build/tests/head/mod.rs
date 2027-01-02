use super::{
	A, B, CurrentRow, Recorded, adopting, chain_rows, current_state, placements, recorded,
	snapshot, unreadable,
};
use crate::{
	migrations::manifold::{
		build::{Built, Head},
		legacy::Snapshot,
	},
	rooms::manifold::At,
};

const REFUSAL: &str = "a drawn state position does not rise above every migrated state in !r:x";

// The placements of `off_the_tail`, before any copy.
const OFF_THE_TAIL: [(u64, At); 3] = [
	(10, At::Chain(10)),
	(11, At::Side { group: 11, position: 11, anchor: 10 }),
	(12, At::Side { group: 12, position: 12, anchor: 10 }),
];

#[tokio::test]
async fn a_pointer_off_the_tail_gets_a_copy() {
	let (built, sink) = recorded(off_the_tail(), Some(11), 12, 13).await;
	let expected = Built {
		head: Some(Head { version: 13, snapshot: 11 }),
		chain: 2,
		detours: 2,
		largest: 2,
		current: 1,
		..Built::default()
	};

	let [chain, first, second] = OFF_THE_TAIL;
	let placed = [chain, first, second, (13, At::Chain(13))];

	assert_eq!(
		(built, placements(&sink.puts).as_slice(), chain_rows(&sink.puts).as_slice()),
		(Ok(expected), &placed[..], &[(10, A, Some(1)), (13, A, Some(2))][..]),
		"the pointer's state is copied to a drawn chain version, diffed against the tail",
	);
}

#[tokio::test]
async fn a_pointer_equal_to_the_tail_by_content_still_gets_a_copy() {
	let snapshots = [snapshot(10, [(A, 1)]), snapshot(11, [(A, 1)])];
	let (built, sink) = recorded(snapshots, Some(10), 11, 12).await;
	let expected = Built {
		head: Some(Head { version: 12, snapshot: 10 }),
		chain: 3,
		largest: 1,
		current: 1,
		..Built::default()
	};

	let placed = [(10, At::Chain(10)), (11, At::Chain(11)), (12, At::Chain(12))];

	assert_eq!(
		(built, placements(&sink.puts).as_slice(), chain_rows(&sink.puts).as_slice()),
		(Ok(expected), &placed[..], &[(10, A, Some(1))][..]),
		"a pointer is repointed by identity: an equal tail still takes a copy, changing nothing",
	);
}

#[tokio::test]
async fn the_pointer_as_tail_needs_no_copy() {
	let snapshots = [snapshot(10, [(A, 1)]), snapshot(11, [(A, 2)]), snapshot(12, [(A, 3)])];

	let (built, sink) = recorded(snapshots, Some(12), 12, 13).await;
	let expected = Built {
		head: Some(Head { version: 12, snapshot: 12 }),
		chain: 3,
		largest: 1,
		current: 1,
		..Built::default()
	};

	assert_eq!(
		(built, sink.next),
		(Ok(expected), 13),
		"a pointer at the tail is the head, and nothing is drawn",
	);
}

#[tokio::test]
async fn a_pointer_at_the_tail_weighs_the_last_snapshot() {
	let snapshots = [snapshot(10, [(A, 1)]), snapshot(11, [(A, 1), (B, 2)])];
	let (built, sink) = recorded(snapshots, Some(10), 11, 12).await;
	let expected = Built {
		head: Some(Head { version: 10, snapshot: 10 }),
		chain: 1,
		detours: 1,
		largest: 2,
		current: 1,
		..Built::default()
	};

	let placed = [(10, At::Chain(10)), (11, At::Side { group: 11, position: 11, anchor: 10 })];

	assert_eq!(
		(built, placements(&sink.puts).as_slice(), sink.next),
		(Ok(expected), &placed[..], 12),
		"the last snapshot is weighed against the pointer's state at the tail, and nothing is \
		 drawn",
	);
}

#[tokio::test]
async fn a_skipped_pointer_writes_no_copy() {
	let expected = Built {
		skipped: true,
		chain: 2,
		unreadable: 1,
		largest: 2,
		..Built::default()
	};

	let placed = [(10, At::Chain(10)), (11, At::Chain(11))];
	let cases = [
		(12, "a pointer whose snapshot does not read"),
		(99, "a pointer naming no snapshot of the room"),
		(0, "a pointer of 0"),
	];

	for (pointer, description) in cases {
		let (built, sink) = recorded(skipped(), Some(pointer), 12, 13).await;

		assert_eq!(
			(built, placements(&sink.puts).as_slice(), sink.next),
			(Ok(expected), &placed[..], 13),
			"{description} is skipped: the last readable snapshot extends the chain, and \
			 nothing is drawn",
		);
	}
}

#[tokio::test]
async fn an_adopted_state_is_copied_to_the_room() {
	let copied = Built {
		head: Some(Head { version: 30, snapshot: 21 }),
		chain: 1,
		..Built::default()
	};

	let copy = (30, At::Chain(30));
	let adopted = Snapshot { dropped: 2, ..snapshot(21, [(A, 1)]) };
	let (built, sink) = adopting([], adopted, 12, 30).await;
	let expected = Built {
		dropped: 2,
		largest: 1,
		current: 1,
		..copied
	};

	assert_eq!(
		(built, placements(&sink.puts).as_slice(), chain_rows(&sink.puts).as_slice()),
		(Ok(expected), &[copy][..], &[(30, A, Some(1))][..]),
		"a room with no snapshot starts its chain at the copy, and the adopted read is counted",
	);

	let (built, sink) = adopting([], snapshot(21, []), 12, 30).await;

	assert_eq!(
		(built, placements(&sink.puts).as_slice(), sink.puts.len()),
		(Ok(copied), &[copy][..], 2),
		"an empty adopted state is a version with an index row, a meta row and no cell",
	);

	let snapshots = [snapshot(10, [(A, 1)]), snapshot(11, [(A, 1), (B, 2)])];
	let (built, sink) = adopting(snapshots, snapshot(21, [(A, 1)]), 12, 30).await;
	let expected = Built {
		chain: 2,
		detours: 1,
		largest: 2,
		current: 1,
		..copied
	};

	let detour = (11, At::Side { group: 11, position: 11, anchor: 10 });
	let placed = [(10, At::Chain(10)), detour, copy];

	assert_eq!(
		(built, placements(&sink.puts).as_slice(), chain_rows(&sink.puts).as_slice()),
		(Ok(expected), &placed[..], &[(10, A, Some(1))][..]),
		"the last snapshot is weighed against the adopted state, which the tail already holds",
	);

	let (built, sink) = adopting([], unreadable(21), 12, 30).await;
	let expected = Built { skipped: true, ..Built::default() };

	assert_eq!(
		(built, sink.puts.len(), sink.next),
		(Ok(expected), 0, 30),
		"an adopted snapshot that does not read skips the room: nothing is drawn or written",
	);
}

#[tokio::test]
async fn a_pointerless_room_ends_at_its_last_chain_version() {
	let (built, sink) = recorded(skipped(), None, 12, 13).await;
	let expected = Built {
		head: Some(Head { version: 11, snapshot: 11 }),
		chain: 2,
		unreadable: 1,
		largest: 2,
		..Built::default()
	};

	let placed = [(10, At::Chain(10)), (11, At::Chain(11))];

	assert_eq!(
		(built, placements(&sink.puts).as_slice(), sink.next),
		(Ok(expected), &placed[..], 13),
		"with no pointer the last snapshot extends the chain and is the head",
	);
}

#[tokio::test]
async fn a_drawn_position_at_or_below_the_ceiling_refuses() {
	let cases = [
		(12, 12, "a draw at the ceiling"),
		(10, 12, "a draw at the tail"),
		(11, 12, "a draw at a detour above the tail"),
		(13, 20, "a draw at another room's handle"),
	];

	for (next, ceiling, description) in cases {
		let (built, sink) = recorded(off_the_tail(), Some(11), ceiling, next).await;

		// Without the copy the build writes 7 rows: 3 for the chain version, 2 for each detour.
		assert_eq!(
			(
				built.as_ref().map_err(String::as_str),
				placements(&sink.puts).as_slice(),
				chain_rows(&sink.puts).as_slice(),
				sink.puts.len(),
			),
			(Err(REFUSAL), &OFF_THE_TAIL[..], &[(10, A, Some(1))][..], 7),
			"{description} is refused, and no row is written for the copy",
		);
	}
}

/// A room with a pointer gets the pointer's state as its current state, under the
/// version the pointer will name.
///
/// That version is the copy's when the state is copied. A room that ends without a
/// pointer of its own, or whose copy is refused, gets no row.
#[tokio::test]
async fn a_room_keeps_its_pointers_state_as_current_state() {
	let (built, sink) = recorded(off_the_tail(), Some(11), 12, 13).await;
	let rows = [(None, 13), (Some(A), 2)];

	assert_current(built, &sink, Ok(1), &rows, "a pointer off the tail: the copy's version");

	let snapshots = [snapshot(10, [(A, 1)]), snapshot(12, [(A, 3), (B, 4)])];
	let (built, sink) = recorded(snapshots, Some(12), 12, 13).await;
	let rows = [(None, 12), (Some(B), 4), (Some(A), 3)];

	assert_current(built, &sink, Ok(2), &rows, "a pointer at the tail: its own version");

	let (built, sink) = adopting([], snapshot(21, [(A, 1)]), 12, 30).await;
	let rows = [(None, 30), (Some(A), 1)];

	assert_current(built, &sink, Ok(1), &rows, "an adopted state: the copy's version");

	let (built, sink) = adopting([], snapshot(21, []), 12, 30).await;

	assert_current(built, &sink, Ok(0), &[(None, 30)], "a state without cells: a version row");

	for (pointer, description) in [(Some(12), "a skipped pointer"), (None, "no pointer")] {
		let (built, sink) = recorded(skipped(), pointer, 12, 13).await;

		assert_current(built, &sink, Ok(0), &[], description);
	}

	let (built, sink) = recorded(off_the_tail(), Some(11), 12, 12).await;

	assert_current(built, &sink, Err(REFUSAL), &[], "a refused copy");
}

/// Asserts the current state rows a build handed its sink, and the cells it
/// counted in them or the error it ended with.
///
/// The rows are compared in the order written, the version row first.
#[track_caller]
fn assert_current(
	built: Result<Built, String>,
	sink: &Recorded,
	cells: Result<u64, &str>,
	rows: &[CurrentRow<'_>],
	description: &str,
) {
	let counted = built.map(|built| built.current);
	let written = current_state(&sink.current);

	assert_eq!(
		(counted.as_ref().map_err(String::as_str), written.as_slice()),
		(cells.as_ref().map_err(|error| *error), rows),
		"{description}",
	);
}

// A room whose pointer, 11, detours from the tail 10, as does 12 after it.
fn off_the_tail() -> [Snapshot; 3] {
	[snapshot(10, [(A, 1)]), snapshot(11, [(A, 2)]), snapshot(12, [(A, 1), (B, 3)])]
}

// An empty final state would send 11 to the side; 12 does not read.
fn skipped() -> [Snapshot; 3] {
	[snapshot(10, [(A, 1)]), snapshot(11, [(A, 1), (B, 2)]), unreadable(12)]
}
