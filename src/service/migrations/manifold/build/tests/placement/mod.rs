use super::{A, B, C, chain_rows, placements, recorded, snapshot, unreadable};
use crate::{migrations::manifold::build::Built, rooms::manifold::At};

#[tokio::test]
async fn a_linear_room_writes_one_chain() {
	let snapshots = [
		snapshot(10, [(A, 1), (B, 2)]),
		snapshot(11, [(A, 3), (B, 2)]),
		snapshot(12, [(A, 3), (B, 2), (C, 4)]),
	];

	let (built, sink) = recorded(snapshots, Some(12)).await;
	let expected = Built { chain: 3, ..Built::default() };

	let placed = [(10, At::Chain(10)), (11, At::Chain(11)), (12, At::Chain(12))];
	let rows = [(10, B, Some(2)), (10, A, Some(1)), (11, A, Some(3)), (12, C, Some(4))];

	assert_eq!(
		(built, placements(&sink.puts).as_slice(), chain_rows(&sink.puts).as_slice()),
		(Ok(expected), &placed[..], &rows[..]),
		"each snapshot is a chain version holding its changes from the one before",
	);
}

#[tokio::test]
async fn equal_snapshots_stay_on_the_chain_and_a_turn_detours() {
	let snapshots = [
		snapshot(10, [(A, 1)]),
		snapshot(11, [(A, 1)]),
		snapshot(12, [(A, 1), (B, 2)]),
		snapshot(13, [(A, 1)]),
	];

	let (built, sink) = recorded(snapshots, Some(13)).await;
	let expected = Built { chain: 3, detours: 1, ..Built::default() };

	let placed = [
		(10, At::Chain(10)),
		(11, At::Chain(11)),
		(12, At::Side { group: 12, position: 12, anchor: 11 }),
		(13, At::Chain(13)),
	];

	assert_eq!(
		(built, placements(&sink.puts).as_slice(), chain_rows(&sink.puts).as_slice()),
		(Ok(expected), &placed[..], &[(10, A, Some(1))][..]),
		"equal snapshots stay on the chain, and one the next turns from detours",
	);
}

#[tokio::test]
async fn unreadable_snapshots_are_passed_over() {
	let snapshots = [
		snapshot(10, [(A, 1)]),
		unreadable(11),
		snapshot(12, [(A, 1), (B, 2)]),
		snapshot(13, [(A, 1)]),
	];

	let (built, sink) = recorded(snapshots, None).await;
	let expected = Built {
		chain: 2,
		detours: 1,
		unreadable: 1,
		..Built::default()
	};

	let placed = [
		(10, At::Chain(10)),
		(12, At::Side { group: 12, position: 12, anchor: 10 }),
		(13, At::Chain(13)),
	];

	assert_eq!(
		(built, placements(&sink.puts).as_slice()),
		(Ok(expected), &placed[..]),
		"an unreadable snapshot gets no version and anchors nothing",
	);

	let snapshots = [
		snapshot(10, [(A, 1), (B, 2)]),
		snapshot(11, [(A, 1)]),
		unreadable(12),
		snapshot(13, [(A, 1), (B, 2)]),
	];

	let (built, sink) = recorded(snapshots, None).await;
	let placed = [
		(10, At::Chain(10)),
		(11, At::Side { group: 11, position: 11, anchor: 10 }),
		(13, At::Chain(13)),
	];

	assert_eq!(
		(built.map(drop), placements(&sink.puts).as_slice()),
		(Ok(()), &placed[..]),
		"an unreadable snapshot is never the state the one before it is weighed against",
	);
}
