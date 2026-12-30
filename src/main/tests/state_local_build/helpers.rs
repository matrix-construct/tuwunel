use std::{iter::once, time::Duration};

use futures::{StreamExt, TryFutureExt};
use serde_json::{Value, json};
use tokio::time::sleep;
use tuwunel_core::{
	Err, Result, boxed, err,
	ruma::{
		CanonicalJsonObject, EventId, MilliSecondsSinceUnixEpoch, OwnedEventId, OwnedRoomId,
		RoomId, RoomVersionId, UserId,
		events::room::{
			member::{MembershipState, RoomMemberEventContent},
			message::RoomMessageEventContent,
			name::RoomNameEventContent,
		},
		uint,
	},
	utils::{BoolExt, future::within, result::NotFound, time::now_secs},
};
use tuwunel_database::{Deserialized, Interfix};
use tuwunel_matrix::{
	PduEvent,
	pdu::{PduBuilder, into_outgoing_federation},
};
use tuwunel_service::{
	Services,
	rooms::{
		event_handler::{
			BackoffMetrics, PrevWalkMetrics, PrevWalkOutcome, StateLocalMetrics, Verdicts,
		},
		short::ShortStateHash,
	},
};

use super::client::Client;
use crate::sign::sign;

pub(super) type SignedPdu = (PduEvent, CanonicalJsonObject);
pub(super) type HeldFork = (PduEvent, PduEvent, PduEvent, CanonicalJsonObject);

/// A pass a case expects its room to have recorded.
///
/// The origin is left out: every pass in the fixture comes from the server
/// itself, which `assert_recorded` checks.
pub(super) struct ExpectedPass<'a> {
	pub(super) event_id: &'a EventId,
	pub(super) outcome: PrevWalkOutcome,
	pub(super) prevs: u64,
	pub(super) unprocessed: u64,
}

/// Prev-walk and backoff totals read together, so a case can check they agree.
///
/// The Incoming lookups are checked against the gapped and held counts, so both
/// snapshots are taken at the same point of a case. The count of passes still
/// in flight rides along, so a case can check each measured step settled its
/// passes.
#[derive(Clone, Copy)]
pub(super) struct WalkMetrics {
	pub(super) prev_walk: PrevWalkMetrics,
	pub(super) backoff: BackoffMetrics,
	pub(super) in_flight: usize,
}

#[derive(Clone, Copy)]
pub(super) enum PduFailure {
	Missing,
	MalformedMembership,
}

#[derive(Clone, Copy)]
pub(super) enum CacheHandling {
	Clear,
	Preserve,
}

// Context and Disposition mirror the event handler's private on-disk backoff discriminants.
#[derive(Clone, Copy)]
pub(super) enum Context {
	Upgrade = 2,
	Incoming = 3,
}

#[derive(Clone, Copy)]
pub(super) enum Disposition {
	Pending = 0,
	Transient = 1,
	Permanent = 2,
}

#[derive(Clone, Copy)]
pub(super) enum ExpectedWalkOutcome {
	Resolved,
	AllCommitted,
	Unevaluable,
	Error,
}

impl From<Context> for u8 {
	fn from(context: Context) -> Self {
		match context {
			| Context::Upgrade => 2,
			| Context::Incoming => 3,
		}
	}
}

impl From<Disposition> for u64 {
	fn from(disposition: Disposition) -> Self {
		match disposition {
			| Disposition::Pending => 0,
			| Disposition::Transient => 1,
			| Disposition::Permanent => 2,
		}
	}
}

pub(super) async fn held_message_chain(
	services: &Services,
	user_id: &UserId,
	room_id: &RoomId,
	boundary: &EventId,
) -> Result<(PduEvent, PduEvent, CanonicalJsonObject)> {
	set_forward_extremity(services, room_id, boundary).await;

	let (held, _) = sign_outlier_message(services, user_id, room_id, "held corruption").await?;

	set_forward_extremity(services, room_id, held.event_id.as_ref()).await;

	let (top, top_json) =
		sign_outlier_message(services, user_id, room_id, "corruption top").await?;

	Ok((held, top, top_json))
}

/// Holds a message older than the room between a new outlier and `frontier`.
///
/// The prev walk neither upgrades an event older than the room nor walks below
/// it, so the local state walk is the first to read `frontier`.
pub(super) async fn old_held_chain(
	services: &Services,
	user_id: &UserId,
	room_id: &RoomId,
	frontier: &EventId,
) -> Result<SignedPdu> {
	set_forward_extremity(services, room_id, frontier).await;

	let (held, _) = sign_old_outlier_message(services, user_id, room_id, "old held").await?;

	set_forward_extremity(services, room_id, held.event_id.as_ref()).await;
	sign_outlier_message(services, user_id, room_id, "old held top").await
}

pub(super) async fn held_state_fork(
	services: &Services,
	user_id: &UserId,
	room_id: &RoomId,
) -> Result<HeldFork> {
	let (left, left_json) = sign_state(services, user_id, room_id, "fork left").await?;
	let (right, right_json) = sign_state(services, user_id, room_id, "fork right").await?;
	let (top, top_json) = held_fork(
		services,
		user_id,
		room_id,
		(&left, &left_json),
		(&right, &right_json),
		"fork top",
	)
	.await?;

	Ok((left, right, top, top_json))
}

pub(super) async fn held_fork(
	services: &Services,
	user_id: &UserId,
	room_id: &RoomId,
	(left, left_json): (&PduEvent, &CanonicalJsonObject),
	(right, right_json): (&PduEvent, &CanonicalJsonObject),
	top_body: &str,
) -> Result<SignedPdu> {
	services
		.timeline
		.add_pdu_outlier(&left.event_id, left_json);

	services
		.timeline
		.add_pdu_outlier(&right.event_id, right_json);

	set_forward_extremities(services, room_id, [left.event_id.as_ref(), right.event_id.as_ref()])
		.await;

	sign_outlier_message(services, user_id, room_id, top_body).await
}

pub(super) async fn append_state(
	services: &Services,
	user_id: &UserId,
	room_id: &RoomId,
	name: &str,
) -> Result<OwnedEventId> {
	append_pdu(services, room_name(name), user_id, room_id).await
}

pub(super) async fn append_membership(
	services: &Services,
	sender: &UserId,
	room_id: &RoomId,
	member: &UserId,
	membership: MembershipState,
) -> Result<OwnedEventId> {
	let builder = PduBuilder::state(member.as_str(), &RoomMemberEventContent::new(membership));

	append_pdu(services, builder, sender, room_id).await
}

pub(super) async fn append_message(
	services: &Services,
	user_id: &UserId,
	room_id: &RoomId,
	body: &str,
) -> Result<OwnedEventId> {
	let builder = PduBuilder::timeline(&RoomMessageEventContent::text_plain(body));

	append_pdu(services, builder, user_id, room_id).await
}

async fn append_pdu(
	services: &Services,
	builder: PduBuilder,
	sender: &UserId,
	room_id: &RoomId,
) -> Result<OwnedEventId> {
	let state_lock = services.state.mutex.lock(room_id).await;

	services
		.timeline
		.build_and_append_pdu(builder, sender, room_id, &state_lock)
		.await
}

fn room_name(name: &str) -> PduBuilder {
	PduBuilder::state("", &RoomNameEventContent::new(name.to_owned()))
}

pub(super) async fn remove_short_row(services: &Services, map_name: &str, short: u64) -> Result {
	let map = services
		.db
		.get(map_name)
		.map_err(|error| err!("short-id map {map_name} unavailable for {short}: {error}"))?;

	let key = short.to_be_bytes();

	map.exists(&key)
		.await
		.map_err(|error| err!("short-id row {map_name}[{short}] unavailable: {error}"))?;

	map.remove(&key);
	services.clear_cache().await;

	let absent = map.exists(&key).await.is_not_found();

	assert!(absent, "raw short-id mutation left {map_name}[{short}] readable");

	Ok(())
}

pub(super) async fn corrupt_timeline_pdu(
	services: &Services,
	event_id: &EventId,
	failure: PduFailure,
	cache_handling: CacheHandling,
) -> Result {
	let pdu_id = services
		.timeline
		.get_pdu_id(event_id)
		.await
		.map_err(|error| err!("timeline PDU {event_id} has no raw id: {error}"))?;

	let pdus = services
		.db
		.get("pduid_pdu")
		.map_err(|error| err!("timeline PDU map unavailable for {event_id}: {error}"))?;

	pdus.exists(&pdu_id)
		.await
		.map_err(|error| err!("timeline PDU row unavailable for {event_id}: {error}"))?;

	match failure {
		| PduFailure::Missing => {
			pdus.remove(&pdu_id);
		},
		| PduFailure::MalformedMembership => {
			let stored = pdus.get(&pdu_id).await?;
			let pdu = serde_json::from_slice(stored.as_ref()).map(malform_membership)?;

			pdus.insert(&pdu_id, serde_json::to_vec(&pdu)?);
		},
	}

	match cache_handling {
		| CacheHandling::Clear => services.clear_cache().await,
		| CacheHandling::Preserve => {},
	}

	let result = services.timeline.get_pdu_from_id(&pdu_id).await;

	match (failure, result) {
		| (PduFailure::Missing, Err(error)) if error.is_not_found() => Ok(()),
		| (PduFailure::MalformedMembership, Ok(_)) => Ok(()),
		| (PduFailure::Missing, result) =>
			Err!("missing timeline PDU {event_id} returned {result:?}"),
		| (PduFailure::MalformedMembership, result) =>
			Err!("valid malformed-membership PDU {event_id} returned {result:?}"),
	}
}

fn malform_membership(mut pdu: Value) -> Value {
	pdu["content"]["membership"] = Value::Bool(true);
	pdu
}

pub(super) async fn assert_unevaluable(
	services: &Services,
	event_id: &EventId,
	context: &str,
) -> Result {
	let report = services
		.event_handler
		.local_state_report(event_id)
		.await?;

	assert!(report.visited > 0, "{context} did not exercise the local walk");
	assert_eq!(report.gate_drops, 0, "{context} became a denial");
	assert_eq!(
		report.fallback.as_deref(),
		Some("unevaluable"),
		"{context} used the wrong fallback",
	);

	assert_eq!(report.state_len, None, "{context} produced state");

	Ok(())
}

pub(super) async fn assert_no_memo(services: &Services, event_id: &EventId) -> Result {
	let memo = services.db.get("eventid_resolvedstate")?;
	let absent = memo.exists(event_id).await.is_not_found();

	assert!(absent, "failed fork {event_id} wrote a resolved-state memo");

	Ok(())
}

pub(super) async fn plant_memo(
	services: &Services,
	event_id: &EventId,
	shortstatehash: ShortStateHash,
) -> Result {
	let memo = services
		.db
		.get("eventid_resolvedstate")
		.map_err(|error| err!("resolved-state memo map unavailable for {event_id}: {error}"))?;

	memo.raw_aput::<{ size_of::<ShortStateHash>() }, _, _>(event_id.as_bytes(), shortstatehash);

	let stored: ShortStateHash = memo
		.get(event_id)
		.await
		.deserialized()
		.map_err(|error| err!("resolved-state memo for {event_id} was unreadable: {error}"))?;

	assert_eq!(
		stored, shortstatehash,
		"resolved-state memo for {event_id} stored the wrong state hash"
	);

	Ok(())
}

pub(super) async fn assert_fetches(
	services: &Services,
	room_id: &RoomId,
	incoming: &PduEvent,
	incoming_json: CanonicalJsonObject,
	expected: ExpectedWalkOutcome,
	context: &str,
) -> Result {
	let event_id: &EventId = incoming.event_id.as_ref();
	let room_version = services
		.state
		.get_room_version(room_id)
		.await
		.map_err(|error| err!("{context} failed to load the room version: {error}"))?;

	let incoming_json = into_outgoing_federation(incoming_json, &room_version);
	let before = services.event_handler.state_local_metrics();

	let result = services
		.event_handler
		.handle_incoming_pdu(
			services.globals.server_name(),
			room_id,
			event_id,
			incoming_json,
			true,
		)
		.await;

	let after = services.event_handler.state_local_metrics();

	let Err(error) = result else {
		return Err!("{context} did not fall through to federation fetch");
	};

	if error
		.to_string()
		.contains("no candidate servers available")
		.is_false()
	{
		return Err!("{context} failed before federation fetch: {error}");
	}

	assert_one_settled_walk(before, after, expected, context);

	let absent = services
		.timeline
		.non_outlier_pdu_exists(event_id)
		.await
		.is_not_found();

	assert!(absent, "{context} unexpectedly reached the timeline");

	let retained = services.timeline.pdu_exists(event_id).await;

	assert!(retained, "{context} was not retained as an outlier");

	Ok(())
}

pub(super) fn assert_one_settled_walk(
	before: StateLocalMetrics,
	after: StateLocalMetrics,
	expected: ExpectedWalkOutcome,
	context: &str,
) {
	let actual = walk_metrics_delta(&before, &after, context);
	let expected = expected_walk_metrics(expected);

	assert_eq!(actual, expected, "{context} used the wrong local walk outcome");
	assert_eq!(settled_walks(&actual), 1, "{context} did not settle exactly once");
}

fn walk_metrics_delta(
	before: &StateLocalMetrics,
	after: &StateLocalMetrics,
	context: &str,
) -> StateLocalMetrics {
	let delta = field_delta(before, after, context);

	StateLocalMetrics {
		walk_attempts: delta(|metrics| metrics.walk_attempts),
		walk_resolved: delta(|metrics| metrics.walk_resolved),
		fallback_absent: delta(|metrics| metrics.fallback_absent),
		fallback_ceiling: delta(|metrics| metrics.fallback_ceiling),
		fallback_auth_missing: delta(|metrics| metrics.fallback_auth_missing),
		fallback_all_committed: delta(|metrics| metrics.fallback_all_committed),
		fallback_entries: delta(|metrics| metrics.fallback_entries),
		fallback_canary: delta(|metrics| metrics.fallback_canary),
		fallback_create_mismatch: delta(|metrics| metrics.fallback_create_mismatch),
		fallback_unevaluable: delta(|metrics| metrics.fallback_unevaluable),
		fallback_error: delta(|metrics| metrics.fallback_error),
		walk_failures: delta(|metrics| metrics.walk_failures),
		..StateLocalMetrics::default()
	}
}

pub(super) fn counter_delta(after: u64, before: u64, context: &str) -> u64 {
	after
		.checked_sub(before)
		.unwrap_or_else(|| panic!("{context} walk counter decreased"))
}

fn field_delta<'a, Metrics>(
	before: &'a Metrics,
	after: &'a Metrics,
	context: &'a str,
) -> impl Fn(fn(&Metrics) -> u64) -> u64 + 'a {
	move |counter| counter_delta(counter(after), counter(before), context)
}

fn expected_walk_metrics(outcome: ExpectedWalkOutcome) -> StateLocalMetrics {
	match outcome {
		| ExpectedWalkOutcome::Resolved => StateLocalMetrics {
			walk_attempts: 1,
			walk_resolved: 1,
			..StateLocalMetrics::default()
		},
		| ExpectedWalkOutcome::AllCommitted => StateLocalMetrics {
			walk_attempts: 1,
			fallback_all_committed: 1,
			..StateLocalMetrics::default()
		},
		| ExpectedWalkOutcome::Unevaluable => StateLocalMetrics {
			walk_attempts: 1,
			fallback_unevaluable: 1,
			..StateLocalMetrics::default()
		},
		| ExpectedWalkOutcome::Error => StateLocalMetrics {
			walk_attempts: 1,
			fallback_error: 1,
			..StateLocalMetrics::default()
		},
	}
}

fn settled_walks(metrics: &StateLocalMetrics) -> u64 {
	[
		metrics.walk_resolved,
		metrics.fallback_absent,
		metrics.fallback_ceiling,
		metrics.fallback_auth_missing,
		metrics.fallback_all_committed,
		metrics.fallback_entries,
		metrics.fallback_canary,
		metrics.fallback_create_mismatch,
		metrics.fallback_unevaluable,
		metrics.fallback_error,
		metrics.walk_failures,
	]
	.into_iter()
	.sum()
}

pub(super) fn walk_metrics(services: &Services) -> WalkMetrics {
	WalkMetrics {
		prev_walk: services.event_handler.prev_walk_metrics(),
		backoff: services.event_handler.backoff_metrics(),
		in_flight: walks_in_flight(services),
	}
}

pub(super) fn walks_in_flight(services: &Services) -> usize {
	services
		.event_handler
		.prev_walks_in_flight_count()
}

pub(super) fn assert_prev_walk(
	before: WalkMetrics,
	after: WalkMetrics,
	expected: PrevWalkMetrics,
	context: &str,
) {
	let actual = prev_walk_metrics_delta(&before.prev_walk, &after.prev_walk, context);
	let incoming = verdicts_delta(&before.backoff.incoming, &after.backoff.incoming, context);
	let gapped_ends: u64 = [
		actual.held,
		actual.closed,
		actual.fetch_failed,
		actual.fetch_cancelled,
		actual.walked,
	]
	.into_iter()
	.sum();

	let walk_ends: u64 = [actual.appended, actual.not_appended, actual.failed, actual.cancelled]
		.into_iter()
		.sum();

	// A pass dropped during its lookup records no verdict.
	let lookup_bounds = actual
		.gapped
		.saturating_sub(actual.fetch_cancelled)..=actual.gapped;

	let lookups = incoming.lookups();

	assert_eq!(after.in_flight, 0, "{context} left a pass in flight");
	assert_eq!(actual.gapped, gapped_ends, "{context} left a gapped event without an end");
	assert_eq!(actual.walked, walk_ends, "{context} left a walk without an outcome");
	assert_eq!(actual.held, incoming.denied, "{context} held without a backoff denial");
	assert!(
		lookup_bounds.contains(&lookups),
		"{context} looked up the incoming backoff {lookups} times for {} gapped events",
		actual.gapped,
	);

	assert_eq!(actual, expected, "{context} miscounted its prev walk");
}

fn prev_walk_metrics_delta(
	before: &PrevWalkMetrics,
	after: &PrevWalkMetrics,
	context: &str,
) -> PrevWalkMetrics {
	let delta = field_delta(before, after, context);

	// Exhaustive on purpose: a new counter fails to compile until it is covered here.
	PrevWalkMetrics {
		entered: delta(|metrics| metrics.entered),
		gapped: delta(|metrics| metrics.gapped),
		held: delta(|metrics| metrics.held),
		closed: delta(|metrics| metrics.closed),
		fetch_failed: delta(|metrics| metrics.fetch_failed),
		fetch_cancelled: delta(|metrics| metrics.fetch_cancelled),
		walked: delta(|metrics| metrics.walked),
		walked_prevs: delta(|metrics| metrics.walked_prevs),
		capped: delta(|metrics| metrics.capped),
		appended: delta(|metrics| metrics.appended),
		not_appended: delta(|metrics| metrics.not_appended),
		failed: delta(|metrics| metrics.failed),
		cancelled: delta(|metrics| metrics.cancelled),
		unprocessed_prevs: delta(|metrics| metrics.unprocessed_prevs),
	}
}

fn verdicts_delta(before: &Verdicts, after: &Verdicts, context: &str) -> Verdicts {
	let delta = field_delta(before, after, context);

	Verdicts {
		absent: delta(|verdicts| verdicts.absent),
		allowed: delta(|verdicts| verdicts.allowed),
		denied: delta(|verdicts| verdicts.denied),
	}
}

/// Asserts the passes a room recorded, latest first.
///
/// Every pass in the fixture comes from the server itself, so each is expected
/// to name it as the origin.
// size firewall
#[boxed]
pub(super) async fn assert_recorded<'a>(
	services: &'a Services,
	room_id: &'a RoomId,
	expected: &'a [ExpectedPass<'a>],
	context: &'a str,
) {
	let origin = services.globals.server_name();
	let recorded: Vec<_> = services
		.event_handler
		.prev_walk_passes(room_id)
		.map(|pass| (pass.event_id, pass.origin, pass.outcome, pass.prevs, pass.unprocessed))
		.collect()
		.await;

	let expected: Vec<_> = expected
		.iter()
		.map(|pass| {
			let ExpectedPass { event_id, outcome, prevs, unprocessed } = *pass;

			(event_id.to_owned(), Some(origin.to_owned()), Some(outcome), prevs, unprocessed)
		})
		.collect();

	assert_eq!(recorded, expected, "{context} recorded the wrong passes");
}

pub(super) async fn assert_accepts_derived(
	services: &Services,
	room_id: &RoomId,
	incoming: &PduEvent,
	incoming_json: CanonicalJsonObject,
	context: &str,
) -> Result {
	let before = services.event_handler.state_local_metrics();

	assert_accepts(services, room_id, incoming, incoming_json, context).await?;

	let after = services.event_handler.state_local_metrics();

	assert_eq!(after, before, "{context} left the derived path");

	assert_no_memo(services, &incoming.event_id).await
}

pub(super) async fn assert_accepts(
	services: &Services,
	room_id: &RoomId,
	incoming: &PduEvent,
	incoming_json: CanonicalJsonObject,
	context: &str,
) -> Result {
	let absent = services
		.timeline
		.non_outlier_pdu_exists(incoming.event_id.as_ref())
		.await
		.is_not_found();

	assert!(absent, "{context} unexpectedly started in the timeline");

	let handled = redeliver(services, room_id, incoming, incoming_json, context).await?;

	assert!(handled, "{context} did not continue through local state");

	services
		.timeline
		.non_outlier_pdu_exists(incoming.event_id.as_ref())
		.await
		.map_err(|error| err!("{context} did not reach the timeline: {error}"))
}

pub(super) async fn redeliver(
	services: &Services,
	room_id: &RoomId,
	incoming: &PduEvent,
	incoming_json: CanonicalJsonObject,
	context: &str,
) -> Result<bool> {
	let room_version = services
		.state
		.get_room_version(room_id)
		.await
		.map_err(|error| err!("{context} failed to load the room version: {error}"))?;

	let incoming_json = into_outgoing_federation(incoming_json, &room_version);

	services
		.event_handler
		.handle_incoming_pdu(
			services.globals.server_name(),
			room_id,
			incoming.event_id.as_ref(),
			incoming_json,
			true,
		)
		.await
		.map(|handled| handled.is_some())
		.map_err(|error| err!("{context} failed to handle the incoming PDU: {error}"))
}

pub(super) async fn restore_room_state(
	services: &Services,
	room_id: &RoomId,
	shortstatehash: ShortStateHash,
	event_id: &EventId,
) {
	let state_lock = services.state.mutex.lock(room_id).await;

	services
		.state
		.set_room_state(room_id, shortstatehash, &state_lock);

	services
		.state
		.set_forward_extremities(room_id, once(event_id), &state_lock)
		.await
		.expect("the forward extremities are replaced");
}

/// Checks that a room is back at the state `intact`.
///
/// Every entry of the state must still read, whatever the fixture damaged beside
/// it.
pub(super) async fn assert_restored(
	services: &Services,
	room_id: &RoomId,
	intact: ShortStateHash,
	fixture: &str,
) -> Result {
	let restored = services
		.state
		.get_room_shortstatehash(room_id)
		.await?;

	assert_eq!(restored, intact, "{fixture} fixture did not restore the current room state");

	services
		.state_accessor
		.state_full_keyed_complete(intact)
		.map_ok(drop)
		.map_err(|error| err!("{fixture} fixture corrupted the restored state: {error}"))
		.await
}

pub(super) async fn set_forward_extremity(
	services: &Services,
	room_id: &RoomId,
	event_id: &EventId,
) {
	let state_lock = services.state.mutex.lock(room_id).await;

	services
		.state
		.set_forward_extremities(room_id, once(event_id), &state_lock)
		.await
		.expect("the forward extremities are replaced");
}

pub(super) async fn set_forward_extremities<const N: usize>(
	services: &Services,
	room_id: &RoomId,
	event_ids: [&EventId; N],
) {
	let state_lock = services.state.mutex.lock(room_id).await;

	services
		.state
		.set_forward_extremities(room_id, event_ids.into_iter(), &state_lock)
		.await
		.expect("the forward extremities are replaced");
}

/// The room's forward extremities, in key order.
///
/// Collected in key order, so two readings of the same leaves compare equal.
pub(super) async fn forward_extremities(
	services: &Services,
	room_id: &RoomId,
) -> Vec<OwnedEventId> {
	services
		.state
		.get_forward_extremities(room_id)
		.map(ToOwned::to_owned)
		.collect()
		.await
}

pub(super) async fn sign_outlier_message(
	services: &Services,
	user_id: &UserId,
	room_id: &RoomId,
	body: &str,
) -> Result<SignedPdu> {
	let (pdu, pdu_json) = sign_message(services, user_id, room_id, body).await?;

	services
		.timeline
		.add_pdu_outlier(&pdu.event_id, &pdu_json);

	Ok((pdu, pdu_json))
}

pub(super) async fn sign_old_outlier_message(
	services: &Services,
	user_id: &UserId,
	room_id: &RoomId,
	body: &str,
) -> Result<SignedPdu> {
	let builder = PduBuilder {
		timestamp: Some(MilliSecondsSinceUnixEpoch(uint!(1))),
		..PduBuilder::timeline(&RoomMessageEventContent::text_plain(body))
	};

	let (pdu, pdu_json) = sign(services, user_id, room_id, builder).await?;

	services
		.timeline
		.add_pdu_outlier(&pdu.event_id, &pdu_json);

	Ok((pdu, pdu_json))
}

// size firewall
#[boxed]
pub(super) async fn sign_message<'a>(
	services: &'a Services,
	user_id: &'a UserId,
	room_id: &'a RoomId,
	body: &'a str,
) -> Result<SignedPdu> {
	let builder = PduBuilder::timeline(&RoomMessageEventContent::text_plain(body));

	sign(services, user_id, room_id, builder).await
}

pub(super) async fn sign_state(
	services: &Services,
	user_id: &UserId,
	room_id: &RoomId,
	name: &str,
) -> Result<SignedPdu> {
	let builder = room_name(name);

	sign(services, user_id, room_id, builder).await
}

pub(super) fn suppress_upgrade(services: &Services, event_id: &EventId) -> Result {
	let forever = u64::MAX;

	plant_backoff_row(services, Context::Upgrade, event_id, 0, Disposition::Permanent, forever)
}

pub(super) fn plant_backoff_rows(
	services: &Services,
	context: Context,
	event_id: &EventId,
	disposition: Disposition,
	rows: u32,
) -> Result {
	let now = now_secs();
	let minute = u32::try_from(now / 60)?;
	let ages = 1..=rows;

	ages.map(|age| minute.saturating_sub(age))
		.try_for_each(|bucket| {
			plant_backoff_row(services, context, event_id, bucket, disposition, now)
		})
}

pub(super) fn plant_backoff_row(
	services: &Services,
	context: Context,
	event_id: &EventId,
	bucket: u32,
	disposition: Disposition,
	secs: u64,
) -> Result {
	services
		.db
		.get("eventid_backoff")?
		.put((u8::from(context), event_id, bucket), (u64::from(disposition), secs));

	Ok(())
}

pub(super) async fn backoff_rows(
	services: &Services,
	context: Context,
	event_id: &EventId,
) -> Result<usize> {
	let rows = services
		.db
		.get("eventid_backoff")?
		.count_prefix(&(u8::from(context), event_id, Interfix))
		.await;

	Ok(rows)
}

pub(super) async fn create_room(
	services: &Services,
	base: &str,
	token: &str,
) -> Result<OwnedRoomId> {
	create_room_with_body(services, base, token, json!({})).await
}

pub(super) async fn create_room_version(
	services: &Services,
	base: &str,
	token: &str,
	room_version: &RoomVersionId,
) -> Result<OwnedRoomId> {
	create_room_with_body(services, base, token, json!({ "room_version": room_version.as_str() }))
		.await
}

async fn create_room_with_body(
	services: &Services,
	base: &str,
	token: &str,
	body: Value,
) -> Result<OwnedRoomId> {
	Client { services, base, token }
		.create_room(&body)
		.await
}

/// Probes every millisecond until the probe finds its value, for up to five
/// seconds.
///
/// A probe still empty at the deadline fails with the `missed` message.
pub(super) async fn poll<T>(probe: impl Fn() -> Option<T>, missed: &str) -> Result<T> {
	within(Duration::from_secs(5), until_found(probe), missed).await
}

async fn until_found<T>(probe: impl Fn() -> Option<T>) -> T {
	loop {
		if let Some(found) = probe() {
			break found;
		}

		sleep(Duration::from_millis(1)).await;
	}
}
