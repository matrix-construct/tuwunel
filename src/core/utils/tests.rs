use std::{
	borrow::Cow,
	future::Ready,
	io::{Error as IoError, ErrorKind as IoErrorKind},
	iter::empty,
	panic::{AssertUnwindSafe, catch_unwind},
	pin::Pin,
	sync::{
		Arc, Mutex,
		atomic::{AtomicBool, Ordering},
	},
	task::{Context, Waker},
	thread::sleep,
	time::Duration,
};

use futures::{
	FutureExt, StreamExt,
	future::{OptionFuture, ready, try_join},
};
use http::HeaderValue;
use itertools::Itertools;
use serde_json::value::RawValue as RawJsonValue;
use tokio::{spawn, sync::Barrier};
use url::Url;

use crate::{
	Error, Result, at, checked,
	utils::{
		IterStream, MutexMap, budget,
		debug::str_truncated,
		future::OptionFutureExt,
		html::{escape, escape_template_value},
		increment,
		json::is_empty_object,
		math::usize_from_f64,
		page,
		set::{
			difference_sorted_stream2, intersection, intersection_sorted_stream2,
			overlay_sorted_stream2_by, union_sorted_stream2_by,
		},
		stream::{TryIgnore, TryTools},
		sys::page_size,
		time::{now, parse_retry_after, pretty, until, until_token, whole_seconds},
		two_phase_counter::Counter,
		url::{hostname_matches_domain, is_loopback},
	},
};

type CounterCallback = Box<dyn Fn(u64) -> Result + Send + Sync>;

type Observations<T> = Arc<Mutex<Vec<T>>>;

type OverlayEntry = Result<(&'static str, Option<u8>), &'static str>;

type Overlaid = Result<(&'static str, u8), &'static str>;

#[test]
fn increment_none() {
	let bytes: [u8; 8] = increment(None);
	let res = u64::from_be_bytes(bytes);

	assert_eq!(res, 1);
}

#[test]
fn increment_fault() {
	let start: u8 = 127;
	let bytes: [u8; 1] = start.to_be_bytes();
	let bytes: [u8; 8] = increment(Some(&bytes));
	let res = u64::from_be_bytes(bytes);

	assert_eq!(res, 1);
}

#[test]
fn increment_norm() {
	let start: u64 = 1_234_567;
	let bytes: [u8; 8] = start.to_be_bytes();
	let bytes: [u8; 8] = increment(Some(&bytes));
	let res = u64::from_be_bytes(bytes);

	assert_eq!(res, 1_234_568);
}

#[test]
fn increment_wrap() {
	let start = u64::MAX;
	let bytes: [u8; 8] = start.to_be_bytes();
	let bytes: [u8; 8] = increment(Some(&bytes));
	let res = u64::from_be_bytes(bytes);

	assert_eq!(res, 0);
}

#[test]
fn checked_add() {
	let a = 1234;
	let res = checked!(a + 1).unwrap();
	assert_eq!(res, 1235);
}

#[test]
#[should_panic(expected = "overflow")]
fn checked_add_overflow() {
	let a = u64::MAX;
	let res = checked!(a + 1).expect("overflow");
	assert_eq!(res, 0);
}

#[test]
fn usize_from_f64_truncates() {
	assert_eq!(usize_from_f64(42.75).unwrap(), 42);
	assert_eq!(usize_from_f64(-0.0).unwrap(), 0);
}

#[test]
fn usize_from_f64_rejects_invalid_values() {
	for value in [-1.0, -0.25, f64::NEG_INFINITY, f64::NAN, f64::INFINITY] {
		assert!(matches!(usize_from_f64(value), Err(Error::Arithmetic(_))), "accepted {value:?}");
	}
}

#[test]
fn usize_from_f64_enforces_exclusive_bound() {
	let exponent = i32::try_from(usize::BITS).expect("usize width fits i32");
	let bound = 2.0_f64.powi(exponent);
	let spacing = 1_usize << usize::BITS.saturating_sub(f64::MANTISSA_DIGITS);
	let preceding = usize::MAX - (spacing - 1);

	assert_eq!(usize_from_f64(bound.next_down()).unwrap(), preceding);
	assert!(matches!(usize_from_f64(bound), Err(Error::Arithmetic(_))));
	assert!(matches!(usize_from_f64(bound.next_up()), Err(Error::Arithmetic(_))));
}

#[test]
fn pretty_zero_pads_the_fraction() {
	assert_eq!(pretty(Duration::from_secs(12 * 60 + 3)), "12.05 minutes");
}

#[test]
fn pretty_bounds_subsecond_fractions() {
	assert_eq!(pretty(Duration::from_micros(1_500)), "1.50 milliseconds");
	assert_eq!(pretty(Duration::from_nanos(2_250)), "2.25 microseconds");
	assert_eq!(pretty(Duration::from_millis(250)), "250.00 milliseconds");
	assert_eq!(pretty(Duration::from_micros(2)), "2.00 microseconds");
	assert_eq!(pretty(Duration::from_micros(999)), "999.00 microseconds");
	assert_eq!(pretty(Duration::from_millis(1)), "1.00 milliseconds");
	assert_eq!(pretty(Duration::from_millis(999)), "999.00 milliseconds");
	assert_eq!(pretty(Duration::from_secs(1)), "1.00 seconds");
}

#[test]
fn str_truncated_rounds_inside_middle_scalar() {
	assert_eq!(format!("{:?}", str_truncated("aéz", 2)), "\"aé\"...");
}

#[test]
fn str_truncated_rounds_inside_final_scalar() {
	assert_eq!(format!("{:?}", str_truncated("aé", 2)), "\"aé\"...");
}

#[tokio::test]
async fn mutex_map_cleanup() {
	let map = MutexMap::<String, ()>::new();

	let lock = map.lock("foo").await;
	assert!(!map.is_empty(), "map must not be empty");

	drop(lock);
	assert!(map.is_empty(), "map must be empty");
}

#[tokio::test]
async fn mutex_map_contend() {
	let map = Arc::new(MutexMap::<String, ()>::new());
	let seq = Arc::new([Barrier::new(2), Barrier::new(2)]);
	let str = "foo".to_owned();

	let seq_ = seq.clone();
	let map_ = map.clone();
	let str_ = str.clone();
	let join_a = spawn(async move {
		let _lock = map_.lock(&str_).await;

		assert!(!map_.is_empty(), "A0 must not be empty");
		seq_[0].wait().await;
		assert!(map_.contains(&str_), "A1 must contain key");
	});

	let seq_ = seq.clone();
	let map_ = map.clone();
	let str_ = str.clone();
	let join_b = spawn(async move {
		let _lock = map_.lock(&str_).await;

		assert!(!map_.is_empty(), "B0 must not be empty");
		seq_[1].wait().await;
		assert!(map_.contains(&str_), "B1 must contain key");
	});

	seq[0].wait().await;
	assert!(map.contains(&str), "Must contain key");
	seq[1].wait().await;

	try_join(join_b, join_a).await.expect("joined");
	assert!(map.is_empty(), "Must be empty");
}

#[tokio::test]
async fn mutex_map_cancel() {
	let map = MutexMap::<String, ()>::new();

	let lock = map.lock("foo").await;
	let contender = poll_pending(map.lock("foo")).expect("must contend");

	drop(lock);
	drop(contender);
	assert!(map.is_empty(), "map must be empty");
}

fn poll_pending<F: Future>(future: F) -> Option<Pin<Box<F>>> {
	let mut future = Box::pin(future); // pinned for the poll, owned for the caller's drop

	future
		.as_mut()
		.poll(&mut Context::from_waker(Waker::noop()))
		.is_pending()
		.then_some(future)
}

#[tokio::test]
async fn mutex_map_keys() {
	let map = MutexMap::<String, ()>::new();
	let sorted_keys = || map.keys().sorted_unstable().collect::<Vec<_>>();

	let foo = map.lock("foo").await;
	let bar = map.lock("bar").await;
	let contender = poll_pending(map.lock("foo")).expect("must contend");

	assert_eq!(sorted_keys(), ["bar", "foo"], "a contended key must be listed once");
	assert_eq!(map.keys().len(), map.len(), "the copy must count each entry once");

	drop(foo);
	assert_eq!(sorted_keys(), ["bar", "foo"], "a key with a contender must stay listed");
	assert!(map.try_lock("foo").is_err(), "the contender must own the released key");

	drop(contender);
	assert_eq!(sorted_keys(), ["bar"], "a dropped contender must release its key");

	drop(bar);
	assert_eq!(map.keys().len(), 0, "an empty map must list no keys");
}

#[tokio::test]
async fn mutex_map_lock_all_locks_each_key_once() {
	let map = MutexMap::<String, ()>::new();
	let keys = ["foo", "bar", "foo"].map(str::to_owned);

	let all = poll_pending(map.lock_all::<_, Vec<_>>(keys));

	assert!(all.is_none(), "a repeated key must not wait for itself");

	let guards: Vec<_> = map
		.lock_all(["foo", "bar"].map(str::to_owned))
		.await;

	assert_eq!(guards.len(), 2, "each key must be locked once");
	assert!(map.try_lock("foo").is_err(), "foo must be held");
	assert!(map.try_lock("bar").is_err(), "bar must be held");

	drop(guards);
	assert!(map.is_empty(), "map must be empty");
}

#[tokio::test]
async fn mutex_map_lock_all_takes_a_self_target_once() {
	let map = MutexMap::<String, ()>::new();
	let target = map
		.lock_all(["foo", "foo"].map(str::to_owned))
		.now_or_never()
		.map(|guards: Vec<_>| guards.len());

	assert_eq!(target, Some(1), "a self-target must take one guard without waiting");
	assert!(map.is_empty(), "map must be empty");
}

#[tokio::test]
async fn mutex_map_lock_all_takes_keys_in_order() {
	let map = MutexMap::<String, ()>::new();

	for keys in [["foo", "bar"], ["bar", "foo"]] {
		let foo = map.lock("foo").await;
		let all = poll_pending(map.lock_all::<_, Vec<_>>(keys.map(str::to_owned)))
			.expect("must wait for foo");

		assert!(map.try_lock("bar").is_err(), "bar must be taken before foo from {keys:?}");

		drop(foo);
		assert_eq!(all.await.len(), 2, "both keys must be locked");
		assert!(map.is_empty(), "map must be empty");
	}
}

#[tokio::test]
async fn mutex_map_try_cleanup() {
	let map = MutexMap::<String, ()>::new();

	let lock = map.lock("foo").await;
	assert!(map.try_lock("foo").is_err(), "must contend");
	assert!(map.try_try_lock("foo").is_err(), "must contend");

	drop(lock);
	assert!(map.is_empty(), "map must be empty");
}

#[test]
fn set_intersection_none() {
	let a: [&str; 0] = [];
	let b: [&str; 0] = [];
	let i = [a.iter(), b.iter()];
	let r = intersection(i.into_iter());
	assert_eq!(r.count(), 0);

	let a: [&str; 0] = [];
	let b = ["abc", "def"];
	let i = [a.iter(), b.iter()];
	let r = intersection(i.into_iter());
	assert_eq!(r.count(), 0);
	let i = [b.iter(), a.iter()];
	let r = intersection(i.into_iter());
	assert_eq!(r.count(), 0);
	let i = [a.iter()];
	let r = intersection(i.into_iter());
	assert_eq!(r.count(), 0);

	let a = ["foo", "bar", "baz"];
	let b = ["def", "hij", "klm", "nop"];
	let i = [a.iter(), b.iter()];
	let r = intersection(i.into_iter());
	assert_eq!(r.count(), 0);
}

#[test]
#[expect(clippy::iter_on_single_items, clippy::many_single_char_names)]
fn set_intersection_all() {
	let a = ["foo"];
	let b = ["foo"];
	let i = [a.iter(), b.iter()];
	let r = intersection(i.into_iter());
	assert!(r.eq(["foo"].iter()));

	let a = ["foo", "bar"];
	let b = ["bar", "foo"];
	let i = [a.iter(), b.iter()];
	let r = intersection(i.into_iter());
	assert!(r.eq(["foo", "bar"].iter()));
	let i = [b.iter()];
	let r = intersection(i.into_iter());
	assert!(r.eq(["bar", "foo"].iter()));

	let a = ["foo", "bar", "baz"];
	let b = ["baz", "foo", "bar"];
	let c = ["bar", "baz", "foo"];
	let i = [a.iter(), b.iter(), c.iter()];
	let r = intersection(i.into_iter());
	assert!(r.eq(["foo", "bar", "baz"].iter()));
}

#[test]
#[expect(clippy::iter_on_single_items, clippy::many_single_char_names)]
fn set_intersection_some() {
	let a = ["foo"];
	let b = ["bar", "foo"];
	let i = [a.iter(), b.iter()];
	let r = intersection(i.into_iter());
	assert!(r.eq(["foo"].iter()));
	let i = [b.iter(), a.iter()];
	let r = intersection(i.into_iter());
	assert!(r.eq(["foo"].iter()));

	let a = ["abcdef", "foo", "hijkl", "abc"];
	let b = ["hij", "bar", "baz", "abc", "foo"];
	let c = ["abc", "xyz", "foo", "ghi"];
	let i = [a.iter(), b.iter(), c.iter()];
	let r = intersection(i.into_iter());
	assert!(r.eq(["foo", "abc"].iter()));
}

#[tokio::test]
async fn set_intersection_sorted_stream2() {
	let a = ["bar"];
	let b = ["bar", "foo"];
	let r = intersection_sorted_stream2(a.iter().stream(), b.iter().stream())
		.collect::<Vec<&str>>()
		.await;

	assert_eq!(r, &["bar"]);

	let r = intersection_sorted_stream2(b.iter().stream(), a.iter().stream())
		.collect::<Vec<&str>>()
		.await;

	assert_eq!(r, &["bar"]);

	let a = ["aaa", "ccc", "xxx", "yyy"];
	let b = ["hhh", "iii", "jjj", "zzz"];
	let r = intersection_sorted_stream2(a.iter().stream(), b.iter().stream())
		.collect::<Vec<&str>>()
		.await;

	assert!(r.is_empty(), "{r:?}");

	let a = ["aaa", "ccc", "eee", "ggg"];
	let b = ["aaa", "bbb", "ccc", "ddd", "eee"];
	let r = intersection_sorted_stream2(a.iter().stream(), b.iter().stream())
		.collect::<Vec<&str>>()
		.await;

	assert_eq!(r, &["aaa", "ccc", "eee"]);

	let a = ["aaa", "ccc", "eee", "ggg", "hhh", "iii"];
	let b = ["bbb", "ccc", "ddd", "fff", "ggg", "iii"];
	let r = intersection_sorted_stream2(a.iter().stream(), b.iter().stream())
		.collect::<Vec<&str>>()
		.await;

	assert_eq!(r, &["ccc", "ggg", "iii"]);
}

#[tokio::test]
async fn set_difference_sorted_stream2() {
	let a = ["bar", "foo"];
	let b = ["bar"];
	let r = difference_sorted_stream2(a.iter().stream(), b.iter().stream())
		.collect::<Vec<&str>>()
		.await;

	assert_eq!(r, &["foo"]);

	let r = difference_sorted_stream2(b.iter().stream(), a.iter().stream())
		.collect::<Vec<&str>>()
		.await;

	assert!(r.is_empty(), "{r:?}");

	let a = ["aaa", "ccc", "xxx", "yyy"];
	let b = ["hhh", "iii", "jjj", "zzz"];
	let r = difference_sorted_stream2(a.iter().stream(), b.iter().stream())
		.collect::<Vec<&str>>()
		.await;

	assert_eq!(r, &["aaa", "ccc", "xxx", "yyy"]);

	let a = ["aaa", "ccc", "eee", "ggg"];
	let b = ["aaa", "bbb", "ccc", "ddd", "eee"];
	let r = difference_sorted_stream2(a.iter().stream(), b.iter().stream())
		.collect::<Vec<&str>>()
		.await;

	assert_eq!(r, &["ggg"]);

	let a = ["aaa", "ccc", "eee", "ggg", "hhh", "iii"];
	let b = ["bbb", "ccc", "ddd", "fff", "ggg", "iii"];
	let r = difference_sorted_stream2(a.iter().stream(), b.iter().stream())
		.collect::<Vec<&str>>()
		.await;

	assert_eq!(r, &["aaa", "eee", "hhh"]);
}

#[tokio::test]
async fn set_union_sorted_stream2_by() {
	let by_name = |a: &(&str, u8), b: &(&str, u8)| a.0.cmp(b.0);
	let a = [("aaa", 0), ("ccc", 0), ("eee", 0), ("ggg", 0)];
	let b = [("bbb", 1), ("ccc", 1), ("ggg", 1), ("hhh", 1)];
	let merged = union_sorted_stream2_by(a.into_iter().stream(), b.into_iter().stream(), by_name)
		.collect::<Vec<_>>()
		.await;

	assert_eq!(merged, &[
		("aaa", 0),
		("bbb", 1),
		("ccc", 1),
		("eee", 0),
		("ggg", 1),
		("hhh", 1)
	]);

	let merged = union_sorted_stream2_by(a.into_iter().stream(), empty().stream(), by_name)
		.collect::<Vec<_>>()
		.await;

	assert_eq!(merged, &a);

	let merged = union_sorted_stream2_by(empty().stream(), b.into_iter().stream(), by_name)
		.collect::<Vec<_>>()
		.await;

	assert_eq!(merged, &b);

	let a = [("aaa", 0), ("aaa", 0), ("aaa", 0)];
	let b = [("aaa", 1)];
	let merged = union_sorted_stream2_by(a.into_iter().stream(), b.into_iter().stream(), by_name)
		.collect::<Vec<_>>()
		.await;

	assert_eq!(merged, &[("aaa", 1), ("aaa", 0), ("aaa", 0)]);
}

#[tokio::test]
async fn set_overlay_sorted_stream2_by() {
	let base = [Ok(("a", Some(1))), Ok(("c", Some(1))), Ok(("e", Some(1)))];
	let top = [Ok(("b", Some(2))), Ok(("c", None)), Ok(("e", Some(2))), Ok(("f", None))];

	assert_eq!(
		overlaid(base, top).await,
		[Ok(("a", 1)), Ok(("b", 2)), Ok(("e", 2))],
		"the top wins an equal key, its absent entry hides the key, and no absent entry is \
		 yielded",
	);

	let base = [Ok(("a", Some(1))), Err("base"), Ok(("c", Some(1))), Ok(("e", Some(1)))];
	let top = [Err("top"), Ok(("b", Some(2))), Ok(("c", None)), Ok(("e", Some(2)))];

	assert_eq!(
		overlaid(base, top).await,
		[Err("top"), Ok(("a", 1)), Err("base"), Ok(("b", 2)), Ok(("e", 2))],
		"an error from either stream passes where it stands",
	);

	assert_eq!(
		overlaid([Err("base")], [Err("top")]).await,
		[Err("base"), Err("top")],
		"two errors at the heads both pass, the base's first",
	);
}

async fn overlaid<Base, Top>(base: Base, top: Top) -> Vec<Overlaid>
where
	Base: IntoIterator<Item = OverlayEntry, IntoIter: Send>,
	Top: IntoIterator<Item = OverlayEntry, IntoIter: Send>,
{
	overlay_sorted_stream2_by(base.into_iter().stream(), top.into_iter().stream(), Ord::cmp)
		.collect()
		.await
}

#[test]
fn page_size_is_nonzero() {
	let val = page_size().expect("Failed to get system page size");
	println!("{val:?}");

	assert!(val != 0, "page size was zero");
}

#[test]
fn two_phase_counter_recovers_from_panicking_commit() {
	let refuse = Arc::new(AtomicBool::new(false));
	let refuse_in_commit = refuse.clone();
	let commit: CounterCallback = Box::new(move |count| {
		assert!(
			!refuse_in_commit.load(Ordering::Relaxed),
			"commit refused sequence number {count}"
		);

		Ok(())
	});

	let release: CounterCallback = Box::new(|_| Ok(()));
	let counter = Counter::new(0, commit, release);
	let first = counter.next().expect("first sequence number");

	assert_eq!(*first, 1, "the first sequence number dispatched is one");
	drop(first);

	refuse.store(true, Ordering::Relaxed);
	catch_unwind(AssertUnwindSafe(|| drop(counter.next())))
		.expect_err("a panicking commit callback unwinds out of the counter");

	refuse.store(false, Ordering::Relaxed);
	let second = counter
		.next()
		.expect("the counter outlives a poisoned lock");

	assert_eq!(*second, 2, "the failed dispatch consumed no sequence number");
	assert_eq!(counter.current(), 1, "the retirement value trails the pending permit");
}

#[test]
fn two_phase_counter_retires_each_number_on_its_own() {
	let commit: CounterCallback = Box::new(|_| Ok(()));
	let release: CounterCallback = Box::new(|_| Ok(()));
	let counter = Counter::new(0, commit, release);
	let older = counter.next().expect("older sequence number");
	let newer = counter.next().expect("newer sequence number");

	assert!(!counter.is_retired(*newer), "a pending number has not retired");
	drop(newer);

	assert!(counter.is_retired(2), "a number retires while an older one is pending");
	assert!(!counter.is_retired(1), "the older number is still pending");
	assert!(!counter.is_retired(3), "an undispatched number has not retired");
	assert_eq!(counter.current(), 0, "the retired prefix still waits for the older number");
	drop(older);

	assert!(counter.is_retired(1), "the older number retires on its drop");
	assert!(counter.is_retired(0), "the initial value counts as retired");
}

#[test]
fn two_phase_counter_reports_timed_holds() {
	let holds: Observations<(u64, Duration)> = Arc::default();
	let releases: Observations<u64> = Arc::default();
	let released = releases.clone();
	let commit: CounterCallback = Box::new(|_| Ok(()));
	let release: CounterCallback = Box::new(move |count| {
		released.lock().expect("locked").push(count);
		Ok(())
	});

	let counter = Counter::new(0, commit, release);
	let untimed = counter.next().expect("untimed sequence number");
	let held = holds.clone();

	counter.observe(Box::new(move |id, hold| held.lock().expect("locked").push((id, hold))));

	let first = counter
		.next()
		.expect("first timed sequence number");

	let second = counter
		.next()
		.expect("second timed sequence number");

	sleep(Duration::from_millis(1));
	drop(second);
	drop(untimed);
	drop(first);

	let holds = holds.lock().expect("locked");

	assert!(
		holds.iter().map(at!(0)).eq([3, 2]),
		"each timed permit is reported once, as it retires, and the untimed one never"
	);

	assert!(
		holds
			.iter()
			.all(|(_, hold)| *hold >= Duration::from_millis(1)),
		"a hold spans dispatch to drop"
	);

	assert_eq!(
		*releases.lock().expect("locked"),
		[1, 3],
		"observing leaves retirement and release unchanged"
	);
}

/// An advanced counter dispatches past the floor and never goes back.
///
/// The floor is committed as a dispatch commits a number, and released at once
/// when nothing is pending. A floor at or below the counter changes nothing.
#[test]
fn two_phase_counter_advances_past_a_floor() {
	let commits: Observations<u64> = Arc::default();
	let releases: Observations<u64> = Arc::default();
	let (committed, released) = (commits.clone(), releases.clone());
	let commit: CounterCallback = Box::new(move |count| {
		committed.lock().expect("locked").push(count);
		Ok(())
	});

	let release: CounterCallback = Box::new(move |count| {
		released.lock().expect("locked").push(count);
		Ok(())
	});

	let counter = Counter::new(5, commit, release);

	assert_eq!(counter.advance(100).expect("advanced"), 5, "the value before is returned");
	assert_eq!(counter.current(), 100, "with nothing pending the floor retires at once");
	assert_eq!(counter.dispatched(), 100);

	let next = counter.next().expect("next sequence number");

	assert_eq!(*next, 101, "the next number dispatched is past the floor");
	drop(next);

	assert_eq!(counter.advance(50).expect("left"), 101, "a lower floor is left alone");
	assert_eq!(counter.advance(101).expect("left"), 101, "an equal floor is left alone");
	assert_eq!(counter.dispatched(), 101);
	assert_eq!(*commits.lock().expect("locked"), [100, 101], "only raises are committed");
	assert_eq!(*releases.lock().expect("locked"), [100, 101]);
}

/// Numbers pending when the counter advances still hold the retirement value
/// beneath them, and once the last of them retires it reaches past the floor.
#[test]
fn two_phase_counter_advances_over_pending_numbers() {
	let releases: Observations<u64> = Arc::default();
	let released = releases.clone();
	let commit: CounterCallback = Box::new(|_| Ok(()));
	let release: CounterCallback = Box::new(move |count| {
		released.lock().expect("locked").push(count);
		Ok(())
	});

	let counter = Counter::new(0, commit, release);
	let pending = counter.next().expect("pending sequence number");

	assert_eq!(counter.advance(100).expect("advanced"), 1);
	assert_eq!(counter.current(), 0, "a pending number holds the retirement value");
	assert!(releases.lock().expect("locked").is_empty(), "nothing is released yet");
	assert!(counter.is_retired(50), "a skipped number has no write to wait for");

	let next = counter.next().expect("next sequence number");

	assert_eq!(*next, 101);
	drop(pending);

	assert_eq!(counter.current(), 100, "the floor retires with the older number");
	drop(next);

	assert_eq!(counter.current(), 101);
	assert_eq!(
		releases.lock().expect("locked").last(),
		Some(&101),
		"the last number to retire releases the frontier past the floor"
	);
}

#[test]
fn hostname_domain_matching_is_case_insensitive_and_label_bounded() {
	for (hostname, domain, expected) in [
		("example.com", "example.com", true),
		("EXAMPLE.COM", ".example.com", true),
		("sub.example.com", "example.com", true),
		("sub.example.com", ".EXAMPLE.COM", true),
		("notexample.com", "example.com", false),
		("example.org", "example.com", false),
		("example.com.", ".", true),
		("example.com", ".", false),
		("example.com", "", false),
	] {
		assert_eq!(
			hostname_matches_domain(hostname, domain),
			expected,
			"hostname {hostname}, domain {domain}",
		);
	}
}

#[test]
fn loopback_hosts_are_localhost_and_loopback_addresses() {
	for (url, expected) in [
		("http://localhost/cb", true),
		("http://LOCALHOST:3001/cb", true),
		("http://127.0.0.1/cb", true),
		("http://127.0.0.2:8080/cb", true),
		("http://[::1]/cb", true),
		("http://[::1]:3001/cb", true),
		("custom://LocalHost/cb", true),
		("smtp://user:pass@127.0.0.1:25", true),
		("smtp://127.0.0.2", true),
		("smtp://[::1]:25", true),
		("smtp://10.0.0.1:25", false),
		("http://localhost.example.com/cb", false),
		("http://example.com/cb", false),
		("http://10.0.0.1/cb", false),
		("http://[::2]/cb", false),
		("com.example.app:/cb", false),
	] {
		let url = Url::parse(url).expect("valid url");

		assert_eq!(is_loopback(&url), expected, "url {url}");
	}
}

#[tokio::test]
async fn option_future_unwrap_or_else_async() {
	let present: OptionFuture<_> = Some(ready(1)).into();

	assert_eq!(present.unwrap_or_else_async(|| ready(2)).await, 1);

	let absent: OptionFuture<_> = None::<Ready<i32>>.into();

	assert_eq!(absent.unwrap_or_else_async(|| ready(2)).await, 2);
}

#[test]
fn budget_skips_items_past_the_limit() {
	let kept: Vec<_> = budget([11, 4, 7, 6], 10, |&size| size)
		.filter_map(Result::ok)
		.collect();

	assert_eq!(kept, [4, 6]);
}

#[tokio::test]
async fn try_unzip_partial_keeps_every_pair_and_error() {
	let items = [Ok((1, 'a')), Err(Error::Arithmetic("unread".into())), Ok((2, 'b'))];
	let ((numbers, letters), errors): ((Vec<_>, Vec<_>), Vec<_>) = items
		.into_iter()
		.stream()
		.try_unzip_partial()
		.await;

	assert_eq!(numbers, [1, 2]);
	assert_eq!(letters, ['a', 'b']);
	assert!(matches!(errors.as_slice(), [Error::Arithmetic(_)]));
}

#[test]
fn is_empty_object_holds_only_for_an_object_without_members() {
	let raw = |json: &str| RawJsonValue::from_string(json.to_owned()).expect("valid JSON");
	let empty = ["{}", "{ }", "{\n\t}"].map(raw);
	let filled = [r#"{"a":1}"#, r#"{ "": {} }"#, "[]", r#""{}""#, "null"].map(raw);

	assert!(empty.iter().all(|json| is_empty_object(json)));
	assert!(filled.iter().all(|json| !is_empty_object(json)));
}

#[test]
fn template_values_cannot_carry_a_placeholder() {
	assert_eq!(escape_template_value("<b>{tok}</b>"), "&lt;b&gt;&#123;tok&#125;&lt;/b&gt;");
	assert_eq!(escape(r#"&amp;<>"'`{}"#), "&amp;amp;&lt;&gt;&quot;&#x27;&#x60;{}");
	assert!(matches!(escape_template_value("plain"), Cow::Borrowed("plain")));
}

#[test]
fn a_bucket_names_the_wait_for_its_next_token() {
	let day = Duration::from_hours(24);

	assert_eq!(until_token(0.17, 0.0), Duration::from_secs(6));
	assert_eq!(until_token(0.17, 0.5), Duration::from_secs(3));
	assert_eq!(until_token(10.0, 0.999), Duration::from_secs(1));
	assert_eq!(until_token(10.0, 50.0), Duration::from_secs(1));
	assert_eq!(until_token(1e-12, 0.0), day);
	assert_eq!(until_token(f64::MIN_POSITIVE, 0.0), day);
	assert_eq!(until_token(0.0, 0.0), day);
	assert_eq!(until_token(0.0, 1.0), day);
}

#[test]
fn a_deadline_names_at_least_a_second() {
	let ahead = until(now() + Duration::from_millis(60_500));

	let minute = 60..=61;

	assert!(minute.contains(&ahead.as_secs()), "{ahead:?}");
	assert_eq!(ahead.subsec_nanos(), 0);
	assert_eq!(until(Duration::ZERO), Duration::from_secs(1));
	assert_eq!(whole_seconds(Duration::from_millis(2_001)), Duration::from_secs(3));
	assert_eq!(whole_seconds(Duration::from_secs(2)), Duration::from_secs(2));
	assert_eq!(whole_seconds(Duration::ZERO), Duration::ZERO);
}

#[test]
fn retry_after_reads_seconds_and_dates_from_now() {
	let parse = |value| parse_retry_after(&HeaderValue::from_static(value));
	let millennium = Duration::from_hours(24 * 365 * 1000);

	assert_eq!(parse("120"), Some(Duration::from_secs(120)));
	assert!(parse("Fri, 31 Dec 9999 23:59:59 GMT").is_some_and(|wait| wait > millennium));
	assert_eq!(parse("Sun, 06 Nov 1994 08:49:37 GMT"), Some(Duration::ZERO));
	assert_eq!(parse("soon"), None);
}

/// Only a record that does not decode is left out; a storage error stays in
/// its place.
///
/// A corrupt block is no transient error, so both kinds are among the items: a
/// caller must fail on either.
#[tokio::test]
async fn ignore_undecodable_keeps_storage_errors() {
	let undecodable = || Error::SerdeDe("a damaged record".into());
	let storage = |kind: IoErrorKind| Error::from(IoError::from(kind));
	let items = [
		Ok(1),
		Err(undecodable()),
		Ok(2),
		Err(storage(IoErrorKind::InvalidData)),
		Err(storage(IoErrorKind::Interrupted)),
		Ok(3),
	];

	let kept: Vec<_> = items
		.into_iter()
		.stream()
		.ignore_undecodable()
		.map(|item: Result<u8>| item.map_err(|error| error.is_io()))
		.collect()
		.await;

	assert_eq!(kept, [Ok(1), Ok(2), Err(true), Err(true), Ok(3)]);
}

#[test]
fn page_names_the_next_offset_while_items_remain() {
	let cases: [(usize, usize, &[u8], Option<usize>); 7] = [
		(0, 2, &[1, 2], Some(2)),
		(1, 1, &[2], Some(2)),
		(1, 2, &[2, 3], None),
		(2, 2, &[3], None),
		(3, 2, &[], None),
		(1, 0, &[], Some(1)),
		(usize::MAX, usize::MAX, &[], None),
	];

	for (from, limit, expected, expected_next) in cases {
		let (items, next) = page([1_u8, 2, 3], from, limit);

		assert!(items.eq(expected.iter().copied()), "wrong items at {from} limit {limit}");
		assert_eq!(next, expected_next, "wrong next offset at {from} limit {limit}");
	}
}
