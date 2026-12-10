use ruma::{events::StateEventType, room_id};
use tuwunel_core::{Error, Result, config::Figment};

use super::{EVENT_ROWS, Staging, T, assert_staged, prev, prev_row, refused};
use crate::{
	Services,
	rooms::manifold::{
		Before, Derived,
		tests::{
			oracle::{Oracle, set},
			rows::store,
			writer::{chain_of, get, point, position, side_of},
		},
		write::side::GroupKind,
	},
	test_utils::fixture,
};

const NO_VERSION: &str = "a state handle names no state version";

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
		.before_state(room_id, &Derived::Handle(base), None, None, &state_lock)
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
		.before_state(room_id, &derived, None, None, &state_lock)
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
			.before_state(room_id, &derived, cell, None, &state_lock)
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
		.before_state(room_id, &derived, Some((&t, "d")), None, &state_lock)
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

/// A prev whose row was rewritten since its derivation keeps the version the
/// event was checked against, and its row records nothing.
///
/// That version is the derivation's after-state when it read one, else the
/// prev's cell over the derived base; over a side base that is no longer its
/// group's tail, a copy restates the group's rows as the base reads them.
#[tokio::test]
async fn a_rewritten_prev_keeps_the_version_its_event_was_checked_against() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let manifold = &services.manifold;
	let room_id = room_id!("!r:x");
	let first = position(services);
	let second = position(services);
	let group = position(services);
	let tail = position(services);
	let oracle = chain_of(Oracle::new(room_id), first, &[set(T, "a", 1)]);
	let oracle = chain_of(oracle, second, &[set(T, "a", 2)]);
	let oracle = side_of(oracle, group, first, &[set(T, "o", 7)]);
	let oracle = side_of(oracle, tail, group, &[set(T, "q", 8)]);

	store(manifold, &oracle)?;
	prev_row(services, 53, second, None);
	prev_row(services, 54, first, None);
	prev_row(services, 55, second, Some(tail));

	let state_lock = services.state.mutex.lock(room_id).await;
	let read = prev(53, "p", first, None);
	let derived = Derived::Prev(&read);
	let before = manifold
		.before_state(room_id, &derived, None, None, &state_lock)
		.await;

	let rows = [set(T, "p", 53)];
	let expected = Staging {
		kind: GroupKind::New,
		anchor: first,
		changes: &rows,
		prev_to_record: None,
		replaced: None,
		case: "a rewritten prev over its derived chain base",
	};

	assert_staged(&before, expected);

	let read = prev(53, "p", first, Some(tail));
	let derived = Derived::Prev(&read);
	let checked = manifold
		.before_state(room_id, &derived, None, None, &state_lock)
		.await;

	assert!(
		matches!(checked, Ok(Before::Committed(handle)) if handle == tail),
		"a rewritten prev keeps the after-state its derivation read: {checked:?}"
	);

	let read = prev(55, "p", first, None);
	let derived = Derived::Prev(&read);
	let before = manifold
		.before_state(room_id, &derived, None, None, &state_lock)
		.await;

	let rows = [set(T, "p", 55)];
	let expected = Staging {
		kind: GroupKind::New,
		anchor: first,
		changes: &rows,
		prev_to_record: None,
		replaced: None,
		case: "a prev rewritten with an after-state the derivation never read",
	};

	assert_staged(&before, expected);

	let read = prev(54, "p", group, None);
	let derived = Derived::Prev(&read);
	let before = manifold
		.before_state(room_id, &derived, None, None, &state_lock)
		.await;

	let rows = [set(T, "o", 7), set(T, "p", 54)];
	let expected = Staging {
		kind: GroupKind::New,
		anchor: first,
		changes: &rows,
		prev_to_record: None,
		replaced: None,
		case: "a rewritten prev over an older side base",
	};

	assert_staged(&before, expected);

	let copy = write_group(services, before?);

	drop(state_lock);

	assert_eq!(get(manifold, copy, T, "o").await?, Some(7), "{copy} keeps the group's override");
	assert_eq!(get(manifold, copy, T, "q").await?, None, "{copy} holds nothing past its base");

	Ok(())
}

/// A prev's row that cannot be read, a prev with no row, and a base naming no
/// version of the room each refuse the event.
///
/// None of them reads as a rewritten prev or as an empty state.
#[tokio::test]
async fn an_unreadable_prev_row_or_base_refuses() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let manifold = &services.manifold;
	let room_id = room_id!("!u:x");
	let base = position(services);
	let missing = position(services);
	let foreign = position(services);
	let oracle = chain_of(Oracle::new(room_id), base, &[set(T, "a", 1)]);
	let other = chain_of(Oracle::new(room_id!("!u:y")), foreign, &[set(T, "a", 1)]);

	store(manifold, &oracle)?;
	store(manifold, &other)?;
	services.db[EVENT_ROWS].insert(&55_u64.to_be_bytes(), [0_u8; 9]);
	prev_row(services, 57, missing, None);
	prev_row(services, 58, foreign, None);
	prev_row(services, 59, base, None);

	let state_lock = services.state.mutex.lock(room_id).await;
	let read = prev(55, "p", base, None);
	let derived = Derived::Prev(&read);
	let unreadable = manifold
		.before_state(room_id, &derived, None, None, &state_lock)
		.await;

	assert!(
		unreadable
			.as_ref()
			.is_err_and(|error| !error.is_not_found()),
		"a 9-byte row refuses the event: {unreadable:?}"
	);

	let read = prev(56, "p", base, None);
	let derived = Derived::Prev(&read);
	let absent = manifold
		.before_state(room_id, &derived, None, None, &state_lock)
		.await;

	assert!(
		absent.as_ref().is_err_and(Error::is_not_found),
		"a prev with no row refuses the event: {absent:?}"
	);

	let cases = [
		(57, missing, "a base with no meta row"),
		(58, foreign, "another room's version as the base"),
	];

	for (event, base, case) in cases {
		let read = prev(event, "p", base, None);
		let derived = Derived::Prev(&read);
		let refusal = manifold
			.before_state(room_id, &derived, None, None, &state_lock)
			.await;

		assert!(refused(&refusal, NO_VERSION), "{case} refuses: {refusal:?}");
	}

	let read = prev(59, "p", base, None);
	let derived = Derived::Prev(&read);
	let accepted = manifold
		.before_state(room_id, &derived, None, None, &state_lock)
		.await;

	assert!(
		accepted
			.as_ref()
			.is_ok_and(|before| before.handle().is_none()),
		"the room's own version is a base: {accepted:?}"
	);

	Ok(())
}

fn write_group(services: &Services, before: Before) -> u64 {
	let Before::Staged { grouped, .. } = before else {
		panic!("a staged before-state");
	};

	let (txn, handle, count) = services
		.manifold
		.stage_group(services.db.txn(), *grouped);

	txn.execute();
	drop(count);

	handle
}
