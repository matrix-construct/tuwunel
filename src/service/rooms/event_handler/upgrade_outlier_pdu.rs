use std::{borrow::Borrow, collections::HashMap, iter::once, sync::Arc, time::Instant};

use futures::{FutureExt, TryFutureExt, TryStreamExt};
use ruma::{
	CanonicalJsonObject, EventId, OwnedEventId, RoomId, RoomVersionId, ServerName,
	events::room::member::MembershipState, room_version_rules::RoomVersionRules,
};
use tuwunel_core::{
	Result, debug, debug_info, debug_warn, implement, is_equal_to, trace,
	utils::{
		BoolExt, IterStream, OptionExt,
		future::OptionFutureExt,
		result::NotFound,
		stream::{TryBroadbandExt, TryReadyExt},
	},
	warn,
};
use tuwunel_matrix::{
	Event, PduEvent,
	pdu::check_fields,
	room::state::resolution::{AuthCheckOutcome, StateMap, auth_check},
	room_version,
};

use self::soft_fail::Verdict;
use super::{
	backoff::{Context, Disposition, UPGRADE_RETRY},
	eval::{Eval, Intake},
	state_local_build::WalkMode,
};
use crate::rooms::{
	state::{IdMapState, Trigger, prune_goal},
	state_compressor::CompressedState,
	timeline::{Incoming, RawPduId},
};

mod soft_fail;
mod state;
#[cfg(test)]
mod tests;

/// How the state at the incoming event was obtained, deciding the memo write
/// at the upgrade site.
#[derive(Clone, Copy)]
enum ResolvedVia {
	Derived,
	Memo,
	Local,
	Fetch,
}

/// Outcome of re-examining an event that already carries a soft-fail marker.
#[derive(Clone, Copy)]
enum Standing {
	/// Evaluate the event.
	///
	/// A re-check of a lapsed marker brings its result, so the soft-fail
	/// computation is settled.
	Evaluate(Option<Weighed>),

	/// The standing verdict holds; leave the event withheld.
	Withheld,
}

/// What the soft-fail checks ahead of the room's state lock find.
///
/// `Waiting` stays apart from `Refused` until the room's current state has judged
/// the event too: a redaction is kept waiting only if that state permits it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Weighed {
	/// No check refuses the event.
	Cleared,

	/// A check refuses the event.
	Refused,

	/// A redaction that only the absence of the event it names holds back
	/// (MSC1659).
	///
	/// It stays soft-failed until that event arrives.
	Waiting,
}

/// An event that passed auth against the state before it, about to be written.
///
/// Both verdicts associate the event with the snapshot before it; only an
/// accepted event can move the room's current state.
struct Accepted<'a> {
	room_id: &'a RoomId,
	room_version: &'a RoomVersionId,
	pdu: &'a PduEvent,

	/// The state before the event, by short state key.
	state_before: HashMap<u64, OwnedEventId>,

	/// The same state, compressed.
	compressed: &'a Arc<CompressedState>,

	/// No other forward extremity survives the event's append, as counted
	/// under the room's state lock before the extremity cap prunes any.
	sole_extremity: bool,
}

#[implement(super::Service)]
#[tracing::instrument(
	name = "upgrade",
	level = "debug",
	ret(level = "debug"),
	skip_all,
	fields(
		lev = %recursion_level,
	),
)]
pub(super) async fn upgrade_outlier_to_timeline_pdu(
	&self,
	eval @ Eval {
		room_id,
		event_id,
		room_version,
		recursion_level,
		create_event_id,
		..
	}: Eval<'_>,
	incoming_pdu: PduEvent,
	mut pdu_json: CanonicalJsonObject,
	intake: Intake,
) -> Result<Option<(RawPduId, bool)>> {
	debug_assert_eq!(event_id, incoming_pdu.event_id(), "the evaluation names the event");

	// Skip the PDU if we already have it as a timeline event
	if let Some(pdu_id) = self.accepted(room_id, event_id).await? {
		return Ok(Some((pdu_id, false)));
	}

	trace!("Upgrading to timeline pdu");

	let timer = Instant::now();
	let room_rules = room_version::rules(room_version)?;

	trace!(format = ?room_rules.event_format, "Checking format");
	check_fields(&pdu_json, &room_rules.event_format)?;
	self.check_event_provenance(&incoming_pdu, &room_rules, Some(create_event_id))?;

	let Standing::Evaluate(settled) = self
		.soft_fail_standing(&incoming_pdu, &room_rules, &mut pdu_json, intake)
		.await?
	else {
		return Ok(None);
	};

	let (state_at_incoming_event, resolved_via) = self
		.resolve_state_at_incoming_event(eval, &incoming_pdu)
		.await?;

	self.auth_check_outlier_pdu(room_id, &incoming_pdu, &room_rules, &state_at_incoming_event)
		.await?;

	let weighed = match settled {
		| Some(weighed) => weighed,
		| None =>
			self.compute_soft_fail(&incoming_pdu, &room_rules, &mut pdu_json, intake)
				.await?,
	};

	// A lapsed marker's re-check found nothing against the event.
	let cleared = settled == Some(Weighed::Cleared);

	// 13. Use state resolution to find new room state
	// We start looking at current room state now, so lets lock the room
	trace!("Locking the room");
	let state_lock = self.services.state.mutex.lock(room_id).await;

	let redacts = incoming_pdu.redacts_id(&room_rules);
	let (_events, placed) = self
		.services
		.timeline
		.lock_event_and_target(event_id, redacts.as_deref())
		.await?;

	let placed = self.row_in_room(room_id, placed).await?;

	// A local signer holding the state lock may have appended it meanwhile.
	if let Some(pdu_id) = placed {
		debug!(?pdu_id, "Appended while this waited for state.");
		return Ok(Some((pdu_id, false)));
	}

	// 14. Check if the event passes auth based on the current room state.
	let soft_fail_current_state = !self
		.current_state_auth_passes(room_id, &incoming_pdu, &room_rules)
		.await?;

	let soft_fail_pre = weighed != Weighed::Cleared;
	let soft_fail = soft_fail_pre || soft_fail_current_state;

	// MSC4354: a sticky event redacted while withheld stays withheld.
	if cleared && !soft_fail && self.sticky_stays_withheld(&incoming_pdu).await {
		drop(state_lock);
		return Ok(None);
	}

	// MSC4354: read before state preparation, which records the server as present.
	let joining_server = self
		.joining_server(room_id, &incoming_pdu, soft_fail)
		.await;

	let extremities = self
		.compute_remaining_extremities(room_id, &incoming_pdu)
		.await?;

	// Before pruning: the cap can hide a branch.
	let sole_extremity = extremities.is_empty();

	let extremities = self
		.prune_extremities_over_cap(room_id, extremities, soft_fail)
		.await;

	trace!("Compressing state...");
	let state_ids_compressed: Arc<CompressedState> = self
		.services
		.state_compressor
		.compress_state_events(
			state_at_incoming_event
				.iter()
				.map(|(ssk, eid)| (ssk, eid.borrow())),
		)
		.try_collect()
		.map_ok(Arc::new)
		.await?;

	// Only complete local or fetched state after positional auth succeeds is
	// reusable; soft-failed events cannot establish it.
	let reusable = matches!(resolved_via, ResolvedVia::Local | ResolvedVia::Fetch) && !soft_fail;

	let accepted = Accepted {
		room_id,
		room_version,
		pdu: &incoming_pdu,
		state_before: state_at_incoming_event,
		compressed: &state_ids_compressed,
		sole_extremity,
	};

	let before = self
		.record_state_before(&accepted, reusable)
		.await?;

	if soft_fail {
		drop(accepted);
		drop(state_ids_compressed);

		// MSC1659: the federation lock, held throughout, lets no event it names arrive meanwhile.
		let awaits = redacts
			.as_deref()
			.filter(|_| weighed == Weighed::Waiting && !soft_fail_current_state);

		let verdict = Verdict {
			pdu: &incoming_pdu,
			before,
			leafs: &extremities,
			// MSC4354: a change to the state that alone refused it weighs it again.
			withhold: soft_fail_current_state && !soft_fail_pre,
			awaits,
		};

		self.record_soft_failed(verdict, &state_lock)
			.await?;

		self.record_outcome(Context::Upgrade, incoming_pdu.event_id(), Disposition::Transient);

		drop(state_lock);
		log_soft_failed(event_id, weighed, soft_fail_current_state, timer);

		return Ok(None);
	}

	// MSC1659: a redaction stored before the event applies as it is placed.
	let timeline = &self.services.timeline;
	let (pdu_json, arrival) = timeline
		.redaction_on_arrival(&incoming_pdu, pdu_json)
		.await?;

	let pdu = arrival.redacted().unwrap_or(&incoming_pdu);

	// An accepted state event, or one adopting a soft-failed branch, moves the
	// room's current state.
	let after = self
		.prepare_accepted_state_after(accepted, &state_lock)
		.await?;

	drop(state_ids_compressed);

	let state = self
		.prepare_incoming_state(&incoming_pdu, before, after.as_ref(), cleared)
		.await?;

	// We use the `state_at_event` instead of `state_after` so we accurately
	// represent the state for this event.
	trace!("Appending pdu to timeline");

	let extremities = extremities
		.iter()
		.map(Borrow::borrow)
		.chain(once(incoming_pdu.event_id()));

	let pdu_id = timeline
		.append_incoming_pdu(Incoming {
			pdu,
			pdu_json,
			new_room_leafs: extremities,
			state,
			state_lock: &state_lock,
			arrival: &arrival,
		})
		.await?;

	drop(state_lock);

	if let Some(server) = joining_server {
		self.services
			.sticky
			.send_to_joined_server(room_id, server)
			.boxed() // cold arm
			.await;
	}

	// The event's write cleared its markers.
	if cleared {
		self.record_success(Context::Upgrade, incoming_pdu.event_id())
			.await;
	}

	debug_info!(
		elapsed = ?timer.elapsed(),
		"Accepted",
	);

	Ok(Some((pdu_id, true)))
}

fn log_soft_failed(event_id: &EventId, weighed: Weighed, current_state: bool, timer: Instant) {
	// Not debug_warn!, which release builds compile out: operators count soft-fails by it.
	warn!(
		%event_id,
		redact_or_policy = weighed != Weighed::Cleared,
		waiting = weighed == Weighed::Waiting && !current_state,
		current_state,
		elapsed = ?timer.elapsed(),
		"Event was soft failed.",
	);
}

/// Whether a sticky event leaving the soft-failed set stays withheld, having
/// been redacted meanwhile (MSC4354).
///
/// Its outcome is recorded when it does. The caller holds the room's state
/// lock, as the redaction marker's writer does, so no redaction lands between
/// this check and the promotion.
#[implement(super::Service)]
async fn sticky_stays_withheld(&self, pdu: &PduEvent) -> bool {
	let refused = self
		.services
		.sticky
		.promotion_refused(pdu.room_id(), pdu)
		.await;

	if refused {
		self.record_outcome(Context::Upgrade, pdu.event_id(), Disposition::Transient);
		debug!(event_id = %pdu.event_id(), "Redacted sticky event stays withheld.");
	}

	refused
}

/// The server of a remote user whose join brings it into the room for the
/// first time (MSC4354).
///
/// Read under the room's state lock, before state preparation records the
/// server as present. A soft-failed join brings no server in.
#[implement(super::Service)]
async fn joining_server<'a>(
	&self,
	room_id: &RoomId,
	pdu: &'a PduEvent,
	soft_fail: bool,
) -> Option<&'a ServerName> {
	let server = pdu.sender().server_name();
	let joining = !soft_fail
		&& !self.services.globals.server_is_ours(server)
		&& pdu.membership_for(pdu.sender()) == Some(MembershipState::Join);

	joining
		.then_async(async || {
			self.services
				.state_cache
				.server_in_room(server, room_id)
				.await
				.is_false()
				.then_some(server)
		})
		.await
		.flatten()
}

/// Prunes the room's forward extremities over the configured cap, counting the
/// incoming event among them unless it is soft-failed.
///
/// Extremities within the cap, or under no cap, come back as they went in.
#[implement(super::Service)]
async fn prune_extremities_over_cap(
	&self,
	room_id: &RoomId,
	extremities: Vec<OwnedEventId>,
	soft_fail: bool,
) -> Vec<OwnedEventId> {
	let config = &self.services.server.config.rooms.extremities;
	let len = extremities
		.len()
		.saturating_add(usize::from(!soft_fail));

	if config.max == 0 || len <= config.max {
		return extremities;
	}

	let goal = prune_goal(len, config.max, config.emergency_max, config.prune_batch);

	self.prune_extremities(room_id, extremities, goal)
		.await
}

#[implement(super::Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn prune_extremities(
	&self,
	room_id: &RoomId,
	mut extremities: Vec<OwnedEventId>,
	goal: usize,
) -> Vec<OwnedEventId> {
	let summary = self
		.services
		.state
		.prune_forward_extremities(room_id, &mut extremities, goal, Trigger::Receive)
		.await;

	debug!(?summary, "Pruned forward extremities over the cap.");
	extremities
}

#[implement(super::Service)]
#[tracing::instrument(
	name = "auth_current",
	level = "debug",
	skip_all,
	fields(%room_id, event_id = %incoming_pdu.event_id()),
)]
async fn current_state_auth_passes(
	&self,
	room_id: &RoomId,
	incoming_pdu: &PduEvent,
	room_rules: &RoomVersionRules,
) -> Result<bool> {
	trace!("Gathering current-state auth events.");
	let auth_events = self
		.services
		.state
		.get_auth_events(
			room_id,
			incoming_pdu.kind(),
			incoming_pdu.sender(),
			incoming_pdu.state_key(),
			incoming_pdu.content(),
			&room_rules.authorization,
			true,
		)
		.await;

	trace!("Performing current-state auth check.");
	let outcome = current_state_auth_outcome(auth_events, async move |auth_events| {
		auth_check(room_rules, incoming_pdu, &*self.services.timeline, &auth_events).await
	})
	.await;

	match outcome {
		| Ok(AuthCheckOutcome::Allow) => Ok(true),
		| Ok(AuthCheckOutcome::Deny(error)) => {
			warn!(
				auth_leg = "current_state",
				event_id = %incoming_pdu.event_id(),
				%room_id,
				%error,
				"Current-state auth check failed; soft-failing event.",
			);

			Ok(false)
		},
		| Err(error) => {
			warn!(
				auth_leg = "current_state",
				event_id = %incoming_pdu.event_id(),
				%room_id,
				%error,
				"Current-state auth check could not be evaluated.",
			);

			Err(error)
		},
	}
}

async fn current_state_auth_outcome<AuthEvents, Check, CheckFuture>(
	auth_events: Result<AuthEvents>,
	check: Check,
) -> Result<AuthCheckOutcome>
where
	Check: FnOnce(AuthEvents) -> CheckFuture,
	CheckFuture: Future<Output = Result<AuthCheckOutcome>>,
{
	check(auth_events?).await
}

/// Re-examines an event that already carries a soft-fail marker.
///
/// The marker is a standing verdict rather than a permanent rejection, so it
/// lapses on the upgrade backoff and the event is weighed again. Asking before
/// state resolution keeps a still-refused event cheap to decline, since a
/// cached policy answer needs no round trip. A redaction still waiting for its
/// event is evaluated in full, so one marked for another reason comes to wait as
/// well. An unreadable marker refuses the event before the check consults its
/// backoff or writes anything of its own.
#[implement(super::Service)]
async fn soft_fail_standing(
	&self,
	incoming_pdu: &PduEvent,
	room_rules: &RoomVersionRules,
	pdu_json: &mut CanonicalJsonObject,
	intake: Intake,
) -> Result<Standing> {
	let event_id = incoming_pdu.event_id();
	let marked = self
		.services
		.pdu_metadata
		.is_event_soft_failed(event_id)
		.await;

	#[cfg(test)]
	let marked = self.standing_marker.read(marked);

	if !marked? {
		return Ok(Standing::Evaluate(None));
	}

	if self
		.is_suppressed(Context::Upgrade, event_id, UPGRADE_RETRY)
		.await
		.is_deny()
	{
		debug!(%event_id, "Soft failed; deferring re-evaluation.");
		return Ok(Standing::Withheld);
	}

	let weighed = self
		.compute_soft_fail(incoming_pdu, room_rules, pdu_json, intake.reweighed())
		.await?;

	if weighed == Weighed::Refused {
		// MSC4354: refused before the state check, it no longer waits on state.
		self.services
			.sticky
			.forfeit(incoming_pdu.room_id(), incoming_pdu)
			.await;

		self.record_outcome(Context::Upgrade, event_id, Disposition::Transient);

		debug!(%event_id, "Still soft failed.");
		return Ok(Standing::Withheld);
	}

	Ok(Standing::Evaluate(Some(weighed)))
}

#[implement(super::Service)]
async fn resolve_state_at_incoming_event(
	&self,
	eval @ Eval {
		room_id, room_version, create_event_id, ..
	}: Eval<'_>,
	incoming_pdu: &PduEvent,
) -> Result<(HashMap<u64, OwnedEventId>, ResolvedVia)> {
	// 10. Fetch missing state and auth chain events by calling /state_ids at
	//     backwards extremities doing all the checks in this list starting at 1.
	//     These are not timeline events.
	trace!("Resolving state at event");

	let state_at_incoming_event = if incoming_pdu.prev_events().count() == 1 {
		self.state_at_incoming_degree_one(incoming_pdu)
			.await?
	} else {
		self.state_at_incoming_resolved(incoming_pdu, room_id, room_version)
			.boxed() // cold arm: multiple prev events
			.await?
	};

	if let Some(state) = state_at_incoming_event {
		return Ok((state, ResolvedVia::Derived));
	}

	let config = &self.services.server.config;
	let enabled = config.federation.resolve_state_locally
		&& config.federation.resolve_state_locally_max > 0
		&& !config.federation.resolve_state_locally_shadow;

	if enabled {
		match self
			.cached_resolved_state(incoming_pdu.event_id())
			.await
		{
			| Ok(Some(state)) => return Ok((self.interned(state).await?, ResolvedVia::Memo)),
			| Ok(None) => (),
			| Err(error) => debug_warn!(
				event_id = %incoming_pdu.event_id(),
				%error,
				"Failed to load resolved state memo.",
			),
		}
	}

	let local = enabled
		.then_async(|| {
			self.state_at_incoming_local(
				room_id,
				incoming_pdu,
				room_version,
				create_event_id,
				WalkMode::Active,
			)
		})
		.await
		.transpose()?
		.flatten();

	if let Some(state) = local {
		return Ok((self.interned(state).await?, ResolvedVia::Local));
	}

	let state = self
		.fetch_state(eval)
		.boxed() // cold arm: federation fallback
		.await?
		.expect("fetch_state always resolves state to some");

	Ok((state, ResolvedVia::Fetch))
}

/// Keys a state map by short state key, interning each key.
#[implement(super::Service)]
async fn interned(&self, state: StateMap<OwnedEventId>) -> Result<HashMap<u64, OwnedEventId>> {
	state
		.into_iter()
		.try_stream()
		.broad_and_then(async |((event_type, state_key), event_id)| {
			self.services
				.short
				.get_or_create_shortstatekey(&event_type, &state_key)
				.map_ok(|shortstatekey| (shortstatekey, event_id))
				.await
		})
		.try_collect()
		.await
}

#[implement(super::Service)]
async fn auth_check_outlier_pdu(
	&self,
	room_id: &RoomId,
	incoming_pdu: &PduEvent,
	room_rules: &RoomVersionRules,
	state_at_incoming_event: &HashMap<u64, OwnedEventId>,
) -> Result {
	// Every event holding a `shorteventid_shortstatehash` row passed spec check 5
	// (auth against the state at its own position) as a hard reject; soft failure
	// (spec check 6) still writes the row, so soft-failed events are valid fold
	// inputs while positionally rejected events never gain a row.

	let state_fetch = IdMapState {
		services: &self.services,
		ids: state_at_incoming_event,
	};

	trace!("Performing positional auth check.");
	auth_check(room_rules, incoming_pdu, &*self.services.timeline, state_fetch)
		.await
		.and_then(AuthCheckOutcome::into_result)
		.inspect_err(|error| {
			warn!(
				auth_leg = "positional",
				event_id = %incoming_pdu.event_id(),
				%room_id,
				%error,
				"Positional auth check failed.",
			);
		})
}

/// Runs the soft-fail checks that come before state resolution.
///
/// A redaction refused for the event it names ends them. One whose event is
/// absent goes on through the others, any of which may refuse it, so it waits
/// for nothing but that event.
#[implement(super::Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn compute_soft_fail(
	&self,
	incoming_pdu: &PduEvent,
	room_rules: &RoomVersionRules,
	pdu_json: &mut CanonicalJsonObject,
	intake: Intake,
) -> Result<Weighed> {
	// Soft fail check before doing state res
	trace!("Performing soft-fail check");
	let weighed = match incoming_pdu.redacts_id(room_rules) {
		| None => Weighed::Cleared,
		| Some(target) =>
			self.weigh_redaction(&target, incoming_pdu)
				.await?,
	};

	// MSC4284: soft-fail when the policy server refuses the event or gives no
	// verdict on it.
	let soft_fail = weighed == Weighed::Refused
		|| self
			.verify_or_fetch_inbound_policy_signature(pdu_json, incoming_pdu)
			.await
			.soft_fails();

	if soft_fail {
		return Ok(Weighed::Refused);
	}

	// Only an event the policy server passes goes on to the antispam receivers.
	let antispam = &self.services.antispam;
	let refused = antispam
		.event_check()
		.map_async(async |check| {
			antispam
				.check_received_event(&check, incoming_pdu)
				.boxed() // size firewall
				.map(|checked| checked.is_err())
				.await
		})
		.unwrap_or(false)
		.await;

	if refused || self.join_vetoed(incoming_pdu, intake).await {
		return Ok(Weighed::Refused);
	}

	Ok(weighed)
}

/// Weighs a received redaction by the event it names.
///
/// A sender below the redact level may redact the events of their own server,
/// which only the event itself can show, so the redaction waits for an event
/// this server does not hold. It is refused when the stored event does not
/// decode.
///
/// # Errors
///
/// A transient storage fault is an error, so an event it hides never reads as
/// absent.
#[implement(super::Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn weigh_redaction(&self, target: &EventId, pdu: &PduEvent) -> Result<Weighed> {
	let target = self.services.timeline.get_pdu(target).await;

	#[cfg(test)]
	let target = self.weighed_target.read_io(target);

	let absent = target.is_missing();
	let target = match target {
		| Err(error) if error.is_transient_io() => return Err(error),
		| target => target.ok(),
	};

	let allowed = self
		.services
		.state_accessor
		.may_redact(target.as_ref(), pdu.sender(), pdu.room_id(), true)
		.await?;

	Ok(match allowed {
		| true => Weighed::Cleared,
		| false if absent => Weighed::Waiting,
		| false => Weighed::Refused,
	})
}

/// Whether the antispam join veto soft-fails a remote user's own join.
///
/// A joining server's join is refused on a deny or a closed fault, since that
/// server awaits the answer and may join elsewhere. A pushed join is refused
/// on a deny alone: its peer hears of no refusal that would prompt it to offer
/// the join again, so a fault would hide it for good. No other intake is
/// asked.
#[implement(super::Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn join_vetoed(&self, pdu: &PduEvent, intake: Intake) -> bool {
	let antispam = &self.services.antispam;

	match intake {
		| Intake::Pushed =>
			antispam
				.accept_pushed_join(pdu)
				.map(|vetoed| vetoed.is_err())
				.await,
		| Intake::Joining =>
			antispam
				.accept_sent_join(pdu)
				.map(|vetoed| vetoed.is_err())
				.await,
		| Intake::Backfilled | Intake::Built | Intake::Filled => false,
	}
}

/// Returns the room's forward extremities that stay beside an event appended
/// now: those it does not cite and no stored event references.
///
/// # Errors
///
/// A stored row that does not decode, a failed cursor read or a failed
/// reference probe returns its error, since the event's replacement of the
/// frontier would drop the unread leaf unreferenced.
#[implement(super::Service)]
pub(crate) async fn compute_remaining_extremities(
	&self,
	room_id: &RoomId,
	incoming_pdu: &PduEvent,
) -> Result<Vec<OwnedEventId>> {
	trace!("Calculating extremities");
	let extremities: Vec<_> = self
		.services
		.state
		.forward_extremities_checked(room_id)
		.ready_try_filter(|&event_id| {
			!incoming_pdu
				.prev_events()
				.any(is_equal_to!(event_id))
		})
		.map_ok(ToOwned::to_owned)
		// Serial, so the error returned is the first unreadable entry's in scan order.
		.try_filter_map(async |event_id| {
			self.services
				.pdu_metadata
				.is_event_referenced(room_id, &event_id)
				.await
				.map(|referenced| referenced.is_false().then_some(event_id))
		})
		.try_collect()
		.await?;

	debug!(
		retained = extremities.len(),
		prev_events = incoming_pdu.prev_events().count(),
		"Retained extremities checked against prev_events.",
	);

	Ok(extremities)
}
