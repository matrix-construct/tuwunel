use std::time::{Duration, Instant};

use ruma::{UserId, api::error::ErrorKind, user_id};
use serde_json::{Value, json};

use super::{Claiming, Claims, PENDING_TTL, Pending};

const IDP: &str = "test-idp";

/// The provider vouches for the sign-in's `email`.
const VOUCHED: bool = true;

/// The provider does not vouch for the sign-in's `email`.
const UNVOUCHED: bool = false;

/// An approval links the first sign-in presenting all of its claims, once.
///
/// A sign-in presenting only some of them is no match and spends nothing.
#[test]
fn an_approval_links_one_sign_in() {
	let now = Instant::now();
	let alice = user_id!("@alice:example.com");
	let mut pending = approvals([(IDP, alice, claims(&[("sub", "a1"), ("email", "a@x")]))], now);

	let presented = claiming(json!({ "sub": "a1", "email": "a@x" }));
	let stranger = claiming(json!({ "sub": "b1", "email": "a@x" }));
	let partial = pending.take(IDP, &stranger, VOUCHED, now);
	let linked = pending.take(IDP, &presented, VOUCHED, now);
	let again = pending.take(IDP, &presented, VOUCHED, now);

	assert_eq!(partial.ok(), Some(None), "a partial match links no one");
	assert_eq!(linked.ok(), Some(Some(alice.to_owned())));
	assert_eq!(again.ok(), Some(None), "the approval is spent");
	assert!(!pending.contains(alice, now));
}

/// An approval lapses once its window has fully passed, and is pruned then.
///
/// The pruning check reads at the original instant, where an entry left in
/// place would still be live.
#[test]
fn a_lapsed_approval_matches_nothing() {
	let now = Instant::now();
	let last = now + PENDING_TTL.saturating_sub(Duration::from_secs(1));
	let alice = user_id!("@alice:example.com");
	let bob = user_id!("@bob:example.com");
	let mut pending = approvals(
		[
			(IDP, alice, claims(&[("email", "a@x")])),
			(IDP, bob, claims(&[("email", "b@x")])),
		],
		now,
	);

	let for_alice = claiming(json!({ "email": "a@x" }));
	let for_bob = claiming(json!({ "email": "b@x" }));
	let live = pending.take(IDP, &for_alice, VOUCHED, last);
	let lapsed = pending.take(IDP, &for_bob, VOUCHED, now + PENDING_TTL);

	assert_eq!(live.ok(), Some(Some(alice.to_owned())), "live until the window ends");
	assert_eq!(lapsed.ok(), Some(None), "lapsed when the window ends");
	assert!(!pending.contains(bob, now), "the lapsed approval is pruned");
}

/// A sign-in matching approvals for two users is refused without naming
/// either, and both approvals stay.
///
/// Keeping them means a retry is refused again rather than falling through to
/// ordinary user selection.
#[test]
fn overlapping_approvals_refuse_and_stay() {
	let now = Instant::now();
	let alice = user_id!("@alice:example.com");
	let bob = user_id!("@bob:example.com");
	let shared = || claims(&[("email", "shared@x")]);
	let mut pending = approvals([(IDP, alice, shared()), (IDP, bob, shared())], now);

	let error = pending
		.take(IDP, &claiming(json!({ "sub": "c1", "email": "shared@x" })), VOUCHED, now)
		.expect_err("an ambiguous sign-in is refused");

	let message = error.message();

	assert!(matches!(error.kind(), ErrorKind::Forbidden), "{error:?}");
	assert!(!message.contains("alice") && !message.contains("bob"), "{message}");
	assert!(pending.contains(alice, now) && pending.contains(bob, now));
}

/// An approval naming `email` refuses a sign-in whose provider does not vouch
/// for the address, and stays for one that does.
///
/// The refusal names neither the user nor the address. Naming `sub` or another
/// claim beside `email` earns the approval no exemption.
#[test]
fn an_unvouched_address_refuses_and_stays() {
	let now = Instant::now();
	let alice = user_id!("@alice:example.com");
	let presented = claiming(json!({ "sub": "a1", "email": "a@x", "preferred_username": "al" }));

	for approved in [
		claims(&[("email", "a@x")]),
		claims(&[("email", "a@x"), ("preferred_username", "al")]),
		claims(&[("sub", "a1"), ("email", "a@x")]),
	] {
		let mut pending = approvals([(IDP, alice, approved)], now);
		let error = pending
			.take(IDP, &presented, UNVOUCHED, now)
			.expect_err("an unvouched address is refused");

		let message = error.message();
		let kept = pending.contains(alice, now);
		let linked = pending.take(IDP, &presented, VOUCHED, now);
		let again = pending.take(IDP, &presented, VOUCHED, now);

		assert!(matches!(error.kind(), ErrorKind::Forbidden), "{error:?}");
		assert!(!message.contains("alice") && !message.contains("a@x"), "{message}");
		assert!(kept, "the refusal keeps the approval");
		assert_eq!(linked.ok(), Some(Some(alice.to_owned())), "a vouched address links");
		assert_eq!(again.ok(), Some(None), "the approval is spent");
	}
}

#[test]
fn an_approval_without_email_ignores_vouching() {
	let now = Instant::now();
	let alice = user_id!("@alice:example.com");
	let mut pending = approvals([(IDP, alice, claims(&[("sub", "a1")]))], now);
	let presented = claiming(json!({ "sub": "a1", "email": "a@x" }));
	let linked = pending.take(IDP, &presented, UNVOUCHED, now);

	assert_eq!(linked.ok(), Some(Some(alice.to_owned())));
}

/// A sign-in presenting two approvals is refused as ambiguous before vouching
/// is considered.
///
/// One approval names an unvouched address, and both stay.
#[test]
fn overlap_is_refused_before_vouching() {
	let now = Instant::now();
	let alice = user_id!("@alice:example.com");
	let bob = user_id!("@bob:example.com");
	let mut pending = approvals(
		[(IDP, alice, claims(&[("email", "a@x")])), (IDP, bob, claims(&[("sub", "a1")]))],
		now,
	);

	let error = pending
		.take(IDP, &claiming(json!({ "sub": "a1", "email": "a@x" })), UNVOUCHED, now)
		.expect_err("an ambiguous sign-in is refused");

	let message = error.message();

	assert!(message.contains("more than one"), "{message}");
	assert!(pending.contains(alice, now) && pending.contains(bob, now));
}

/// Withdrawing a user at no provider in particular clears it at every one.
///
/// A named provider where the user holds no approval withdraws nothing.
#[test]
fn withdrawing_without_a_provider_clears_every_provider() {
	let now = Instant::now();
	let alice = user_id!("@alice:example.com");
	let bob = user_id!("@bob:example.com");
	let mut pending = approvals(
		[
			(IDP, alice, claims(&[("sub", "a1")])),
			("other-idp", alice, claims(&[("sub", "a2")])),
			(IDP, bob, claims(&[("sub", "b1")])),
		],
		now,
	);

	let elsewhere = pending.remove(bob, Some("other-idp"), now);
	let withdrawn = pending.remove(alice, None, now);

	assert_eq!(elsewhere, 0, "bob has no approval at the other provider");
	assert_eq!(withdrawn, 2);
	assert!(!pending.contains(alice, now));
	assert!(pending.contains(bob, now), "only alice's approvals are withdrawn");
}

/// Replacing an approval reports the one replaced only while it is live.
///
/// So an admin replacing a lapsed approval is told it was added.
#[test]
fn replacing_a_lapsed_approval_reports_none() {
	let now = Instant::now();
	let later = now + Duration::from_secs(1);
	let alice = user_id!("@alice:example.com");
	let replaced: Vec<_> = [(now, "a1"), (later, "a2"), (later + PENDING_TTL, "a3")]
		.into_iter()
		.scan(Pending::default(), |pending, (at, sub)| {
			Some(pending.insert(IDP, alice, claims(&[("sub", sub)]), at))
		})
		.collect();

	assert_eq!(replaced, [None, Some(claims(&[("sub", "a1")])), None]);
}

fn approvals<Entries>(entries: Entries, now: Instant) -> Pending
where
	Entries: IntoIterator<Item = (&'static str, &'static UserId, Claims)>,
{
	entries
		.into_iter()
		.fold(Pending::default(), |mut pending, (idp_id, user_id, claims)| {
			pending.insert(idp_id, user_id, claims, now);
			pending
		})
}

fn claims(pairs: &[(&str, &str)]) -> Claims {
	pairs
		.iter()
		.map(|&(claim, value)| (claim.to_owned(), value.to_owned()))
		.collect()
}

fn claiming(userinfo: Value) -> Claiming {
	match userinfo {
		| Value::Object(claiming) => claiming,
		| _ => panic!("userinfo is an object"),
	}
}
