use ruma::{events::StateEventType, room_id};
use tuwunel_core::{Result, config::Figment};

use super::{Staging, T, assert_staged, prev, prev_row};
use crate::{
	rooms::manifold::{
		Before, Derived,
		tests::{
			oracle::{Oracle, set},
			rows::store,
			writer::{chain_of, point, position, side_of},
		},
		write::side::GroupKind,
	},
	test_utils::fixture,
};

/// A named handle is the event's before-state as it is, and so is a prev's
/// after-state once the prev's row records one.
///
/// The derivation read the prev's row before the record was written, so only
/// the row read again under the lock finds it.
#[tokio::test]
async fn a_named_or_recorded_state_is_committed() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let manifold = &services.manifold;
	let room_id = room_id!("!e:x");
	let base = position(services);
	let after = position(services);
	let oracle = chain_of(Oracle::new(room_id), base, &[set(T, "a", 1)]);
	let oracle = chain_of(oracle, after, &[set(T, "p", 50)]);

	store(manifold, &oracle)?;
	prev_row(services, 50, base, Some(after));

	let state_lock = services.state.mutex.lock(room_id).await;
	let named = manifold
		.before_state(room_id, &Derived::Handle(base), None, &state_lock)
		.await;

	assert!(
		matches!(named, Ok(Before::Committed(handle)) if handle == base),
		"a named handle is committed: {named:?}"
	);

	assert_eq!(
		named.as_ref().ok().and_then(Before::handle),
		Some(base),
		"a committed before-state has its handle"
	);

	let read = prev(50, "p", base, None);
	let derived = Derived::Prev(&read);
	let recorded = manifold
		.before_state(room_id, &derived, None, &state_lock)
		.await;

	assert!(
		matches!(recorded, Ok(Before::Committed(handle)) if handle == after),
		"the prev's after-state, recorded since its derivation, is committed: {recorded:?}"
	);

	Ok(())
}

/// A prev whose row records no after-state has its cell set over its
/// before-state, as a version whose write is to record it on the prev's row.
///
/// The event's replaced cell is the prev's event at the prev's cell and the
/// base's value at any other, never the room's tail. A side base that is its
/// group's tail continues the group.
#[tokio::test]
async fn a_prev_without_a_record_sets_its_cell_on_its_base() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let manifold = &services.manifold;
	let room_id = room_id!("!w:x");
	let base = position(services);
	let tail = position(services);
	let group = position(services);
	let anchored = [set(T, "a", 1), set(T, "b", 2), set(T, "c", 3)];
	let oracle = chain_of(Oracle::new(room_id), base, &anchored);
	let oracle = chain_of(oracle, tail, &[set(T, "b", 9)]);
	let oracle = side_of(oracle, group, base, &[set(T, "d", 4)]);

	store(manifold, &oracle)?;
	point(services, room_id, tail).await;
	prev_row(services, 51, base, None);
	prev_row(services, 52, group, None);

	let state_lock = services.state.mutex.lock(room_id).await;
	let t = StateEventType::from(T);
	let read = prev(51, "a", base, None);
	let derived = Derived::Prev(&read);
	let rows = [set(T, "a", 51)];
	let cases = [
		(Some((&t, "x")), None, "another cell, absent at the base"),
		(Some((&t, "b")), Some(2), "another cell, read at the base and not at the tail"),
		(Some((&t, "a")), Some(51), "the prev's own cell"),
		(None, None, "a non-state event"),
	];

	for (cell, replaced, case) in cases {
		let before = manifold
			.before_state(room_id, &derived, cell, &state_lock)
			.await;

		let expected = Staging {
			kind: GroupKind::New,
			anchor: base,
			changes: &rows,
			prev_to_record: Some((51, base)),
			replaced,
			case,
		};

		assert_staged(&before, expected);
		assert!(
			before
				.as_ref()
				.is_ok_and(|before| before.handle().is_none()),
			"{case}: a staged before-state has no handle yet"
		);
	}

	let read = prev(52, "e", group, None);
	let derived = Derived::Prev(&read);
	let before = manifold
		.before_state(room_id, &derived, Some((&t, "d")), &state_lock)
		.await;

	let rows = [set(T, "e", 52)];
	let expected = Staging {
		kind: GroupKind::Continue(group),
		anchor: base,
		changes: &rows,
		prev_to_record: Some((52, group)),
		replaced: Some(4),
		case: "a side base, its group continued and its own row read",
	};

	assert_staged(&before, expected);

	Ok(())
}
