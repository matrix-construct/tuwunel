use std::{
	borrow::Borrow,
	collections::HashMap,
	convert::identity,
	iter::once,
	sync::{
		Arc, OnceLock,
		atomic::{AtomicBool, Ordering},
	},
	time::Instant,
};

use futures::{FutureExt, Stream, StreamExt, TryStreamExt};
use ruma::{
	CanonicalJsonObject, EventId, OwnedEventId, RoomId, RoomVersionId, ServerName,
	events::{StateEventType, room::member::MembershipState},
	room_version_rules::RoomVersionRules,
};
use tuwunel_core::{
	Result, debug, debug_info, debug_warn, implement, is_equal_to, trace,
	utils::{
		BoolExt, IterStream, OptionExt,
		future::ExtExt,
		stream::{BroadbandExt, ReadyExt},
	},
	warn,
};
use tuwunel_matrix::{
	Event, PduEvent,
	pdu::check_rules,
	room::state::resolution::{AuthCheckOutcome, auth_check},
	room_version,
};

use super::{
	backoff::{Context, Disposition, UPGRADE_RETRY},
	eval::Eval,
	state_local_build::WalkMode,
};
use crate::rooms::{
	state::{IdMapState, RoomMutexGuard, Trigger, prune_goal},
	state_compressor::{CompressedState, HashSetCompressStateEvent},
	timeline::{Incoming, RawPduId},
};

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
	/// Evaluate the event. `true` when a re-check already cleared a lapsed
	/// marker, so the soft-fail computation is settled.
	Evaluate(bool),

	/// The standing verdict holds; leave the event withheld.
	Withheld,
}

/// An event that passed auth against the state before it, about to be appended.
///
/// It may still be soft-failed against the room's current state, and then it
/// does not move that state.
struct Accepted<'a> {
	room_id: &'a RoomId,
	room_version: &'a RoomVersionId,
	pdu: &'a PduEvent,

	/// The state before the event, by short state key.
	state_before: HashMap<u64, OwnedEventId>,

	/// The same state, compressed.
	compressed: &'a Arc<CompressedState>,

	/// No other forward extremity survives the event's append, as counted
	/// under the room's state lock before the extremity cap prunes any, and
	/// every stored one read back.
	sole_extremity: bool,

	/// The event is soft-failed, so it never moves the room's state.
	soft_fail: bool,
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
) -> Result<Option<(RawPduId, bool)>> {
	debug_assert_eq!(event_id, incoming_pdu.event_id(), "the evaluation names the event");

	// Skip the PDU if we already have it as a timeline event
	if let Some(pdu_id) = self.accepted(event_id).await {
		return Ok(Some((pdu_id, false)));
	}

	trace!("Upgrading to timeline pdu");

	let timer = Instant::now();
	let room_rules = room_version::rules(room_version)?;

	trace!(format = ?room_rules.event_format, "Checking format");
	check_rules(&pdu_json, &room_rules.event_format)?;
	self.check_event_provenance(&incoming_pdu, &room_rules, Some(create_event_id))?;

	let Standing::Evaluate(cleared) = self
		.soft_fail_standing(&incoming_pdu, &room_rules, &mut pdu_json)
		.await?
	else {
		return Ok(None);
	};

	let (state_at_incoming_event, resolved_via) = self
		.resolve_state_at_incoming_event(eval, &incoming_pdu)
		.await?;

	self.auth_check_outlier_pdu(room_id, &incoming_pdu, &room_rules, &state_at_incoming_event)
		.await?;

	let soft_fail_pre = !cleared
		&& self
			.compute_soft_fail(&incoming_pdu, &room_rules, &mut pdu_json)
			.await?;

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

	// A local signer holding the state lock may have appended it meanwhile.
	if let Some(pdu_id) = placed {
		debug!(?pdu_id, "Appended while this waited for state.");
		return Ok(Some((pdu_id, false)));
	}

	// 14. Check if the event passes auth based on the current room state.
	let soft_fail_current_state = !self
		.current_state_auth_passes(room_id, &incoming_pdu, &room_rules)
		.await?;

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

	let (extremities, complete) = self
		.surviving_extremities(room_id, &incoming_pdu)
		.await;

	// Before pruning: the cap can hide a branch, and a partial read rules none out.
	let sole_extremity = complete && extremities.is_empty();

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
		.collect()
		.map(Arc::new)
		.await;

	// Memoize only complete local or fetched state after positional auth succeeds;
	// soft-failed events cannot establish reusable state.
	if matches!(resolved_via, ResolvedVia::Local | ResolvedVia::Fetch) && !soft_fail {
		self.cache_resolved_state(room_id, incoming_pdu.event_id(), state_ids_compressed.clone())
			.await;
	}

	let accepted = Accepted {
		room_id,
		room_version,
		pdu: &incoming_pdu,
		state_before: state_at_incoming_event,
		compressed: &state_ids_compressed,
		sole_extremity,
		soft_fail,
	};

	// A soft-failed event is not a forward extremity, so it never drives the
	// room's current state; an accepted state event or soft-failed branch does.
	let shortstatehash = self
		.prepare_accepted_state_after(accepted, &state_lock)
		.await?;

	// We use the `state_at_event` instead of `state_after` so we accurately
	// represent the state for this event.
	trace!("Appending pdu to timeline");

	// Incoming event will be referenced in prev_events unless soft-failed.
	let incoming_extremity = once(incoming_pdu.event_id()).filter(|_| !soft_fail);

	let extremities = extremities
		.iter()
		.map(Borrow::borrow)
		.chain(incoming_extremity);

	let pdu_id = self
		.services
		.timeline
		.append_incoming_pdu(Incoming {
			pdu: &incoming_pdu,
			pdu_json,
			new_room_leafs: extremities,
			state_ids_compressed,
			soft_fail,
			shortstatehash,
			state_lock: &state_lock,
		})
		.await?;

	debug_assert!(
		pdu_id.is_some() || soft_fail,
		"Ok(None) returned by timeline for soft-failed PDU's"
	);

	if soft_fail {
		self.services
			.pdu_metadata
			.mark_event_soft_failed(incoming_pdu.event_id());

		// MSC4354: a change to the state that alone refused it weighs it again.
		if soft_fail_current_state && !soft_fail_pre {
			self.services
				.sticky
				.withhold(room_id, &incoming_pdu)
				.await;
		}

		self.record_outcome(Context::Upgrade, incoming_pdu.event_id(), Disposition::Transient);

		drop(state_lock);
		warn!(
			event_id = %incoming_pdu.event_id(),
			redact_or_policy = soft_fail_pre,
			current_state = soft_fail_current_state,
			elapsed = ?timer.elapsed(),
			"Event was soft failed.",
		);

		return Ok(None);
	}

	drop(state_lock);

	if let Some(server) = joining_server {
		self.services
			.sticky
			.send_to_joined_server(room_id, server)
			.boxed() // cold arm
			.await;
	}

	if cleared {
		self.services
			.pdu_metadata
			.clear_event_soft_failed(incoming_pdu.event_id());

		self.record_success(Context::Upgrade, incoming_pdu.event_id())
			.await;
	}

	debug_info!(
		elapsed = ?timer.elapsed(),
		"Accepted",
	);

	Ok(pdu_id.zip(Some(true)))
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
/// cached policy answer needs no round trip.
#[implement(super::Service)]
async fn soft_fail_standing(
	&self,
	incoming_pdu: &PduEvent,
	room_rules: &RoomVersionRules,
	pdu_json: &mut CanonicalJsonObject,
) -> Result<Standing> {
	let event_id = incoming_pdu.event_id();

	if !self
		.services
		.pdu_metadata
		.is_event_soft_failed(event_id)
		.await
	{
		return Ok(Standing::Evaluate(false));
	}

	if self
		.is_suppressed(Context::Upgrade, event_id, UPGRADE_RETRY)
		.await
		.is_deny()
	{
		debug!(%event_id, "Soft failed; deferring re-evaluation.");
		return Ok(Standing::Withheld);
	}

	if self
		.compute_soft_fail(incoming_pdu, room_rules, pdu_json)
		.await?
	{
		// MSC4354: refused before the state check, it no longer waits on state.
		self.services
			.sticky
			.forfeit(incoming_pdu.room_id(), incoming_pdu)
			.await;

		self.record_outcome(Context::Upgrade, event_id, Disposition::Transient);

		debug!(%event_id, "Still soft failed.");
		return Ok(Standing::Withheld);
	}

	Ok(Standing::Evaluate(true))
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
			| Ok(Some(state)) => return Ok((state, ResolvedVia::Memo)),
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
		return Ok((state, ResolvedVia::Local));
	}

	let state = self
		.fetch_state(eval)
		.boxed() // cold arm: federation fallback
		.await?
		.expect("fetch_state always resolves state to some");

	Ok((state, ResolvedVia::Fetch))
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

#[implement(super::Service)]
async fn compute_soft_fail(
	&self,
	incoming_pdu: &PduEvent,
	room_rules: &RoomVersionRules,
	pdu_json: &mut CanonicalJsonObject,
) -> Result<bool> {
	// Soft fail check before doing state res
	trace!("Performing soft-fail check");
	let soft_fail_redact = match incoming_pdu.redacts_id(room_rules) {
		| None => false,
		| Some(redact_id) =>
			!self
				.services
				.state_accessor
				.user_can_redact(&redact_id, incoming_pdu.sender(), incoming_pdu.room_id(), true)
				.await?,
	};

	// MSC4284: soft-fail when the policy server refuses the event or gives no
	// verdict on it.
	let soft_fail = soft_fail_redact
		|| self
			.verify_or_fetch_inbound_policy_signature(pdu_json, incoming_pdu)
			.await
			.soft_fails();

	Ok(soft_fail)
}

/// The room's forward extremities that stay beside an event received now, and
/// whether every stored one read back.
///
/// A row that does not decode, or a failed cursor read, is left out of the
/// survivors and answers `false`.
#[implement(super::Service)]
async fn surviving_extremities(
	&self,
	room_id: &RoomId,
	incoming_pdu: &PduEvent,
) -> (Vec<OwnedEventId>, bool) {
	let complete = AtomicBool::new(true);
	let candidates = self
		.services
		.state
		.forward_extremities_checked(room_id)
		.inspect_err(|error| {
			complete.store(false, Ordering::Relaxed);
			warn!(%room_id, %error, "Unreadable forward extremity.");
		})
		.ready_filter_map(Result::ok);

	let extremities = self
		.remaining_extremities(room_id, incoming_pdu, candidates)
		.await;

	(extremities, complete.into_inner())
}

/// The room's forward extremities that stay beside a client message signed
/// outside the room's lock: those it does not cite and no stored event
/// references.
///
/// A stored row that does not decode, or a failed cursor read, returns its
/// error, since the message's replacement of the frontier would drop that leaf
/// unreferenced.
#[implement(super::Service)]
pub(crate) async fn compute_remaining_extremities(
	&self,
	room_id: &RoomId,
	incoming_pdu: &PduEvent,
) -> Result<Vec<OwnedEventId>> {
	let first_error = OnceLock::new();
	let candidates = self
		.services
		.state
		.forward_extremities_checked(room_id)
		.map(|row| row.map_err(|error| first_error.set(error)).ok())
		.ready_take_while(Option::is_some)
		.ready_filter_map(identity);

	let extremities = self
		.remaining_extremities(room_id, incoming_pdu, candidates)
		.await;

	first_error
		.into_inner()
		.map_or(Ok(extremities), Err)
}

/// The candidates that stay beside an event appended now: those it does not
/// cite and no stored event references.
#[implement(super::Service)]
async fn remaining_extremities<'a, Candidates>(
	&self,
	room_id: &RoomId,
	incoming_pdu: &PduEvent,
	candidates: Candidates,
) -> Vec<OwnedEventId>
where
	Candidates: Stream<Item = &'a EventId> + Send,
{
	// Now we calculate the set of extremities this room has after the incoming
	// event has been applied. We start with the previous extremities (aka leaves)
	trace!("Calculating extremities");
	let extremities: Vec<_> = candidates
		.ready_filter(|&event_id| {
			// Remove any that are referenced by this incoming event's prev_events
			!incoming_pdu
				.prev_events()
				.any(is_equal_to!(event_id))
		})
		.map(ToOwned::to_owned)
		.broad_filter_map(async |event_id| {
			// Only keep those extremities were not referenced yet
			self.services
				.pdu_metadata
				.is_event_referenced(room_id, &event_id)
				.await
				.eq(&false)
				.then_some(event_id)
		})
		.collect()
		.await;

	debug!(
		retained = extremities.len(),
		prev_events = incoming_pdu.prev_events().count(),
		"Retained extremities checked against prev_events.",
	);

	extremities
}

/// Prepares the room's next current state when an accepted event moves it.
///
/// A state event always moves it. So does an event naming a soft-failed prev,
/// whose branch state may hold the soft-failed event and now meets current
/// state at a forward extremity; resolution decides whether that event stays.
#[implement(super::Service)]
async fn prepare_accepted_state_after(
	&self,
	accepted: Accepted<'_>,
	state_lock: &RoomMutexGuard,
) -> Result<Option<u64>> {
	let moves_state = !accepted.soft_fail
		&& (accepted.pdu.state_key().is_some() || self.adopts_soft_failed(accepted.pdu).await);

	moves_state
		.then_async(|| {
			self.resolve_and_prepare_state_after(accepted, state_lock)
				.boxed() // cold arm: state event or adopted branch
		})
		.map(Option::transpose)
		.await
}

#[implement(super::Service)]
async fn adopts_soft_failed(&self, pdu: &PduEvent) -> bool {
	pdu.prev_events()
		.stream()
		.any(|prev| {
			self.services
				.pdu_metadata
				.is_event_soft_failed(prev)
		})
		.await
}

/// Prepares the state after an accepted event as the room's current state.
///
/// A state event that extends the room's state as its sole forward extremity
/// meets no other branch, so its state after is installed as it is: resolving
/// it against the state it extends can hand its cell back to the event it
/// replaced. The state after any other event is resolved against the room's.
#[implement(super::Service)]
async fn resolve_and_prepare_state_after(
	&self,
	Accepted {
		room_id,
		room_version,
		pdu: incoming_pdu,
		state_before,
		compressed,
		sole_extremity,
		..
	}: Accepted<'_>,
	state_lock: &RoomMutexGuard,
) -> Result<u64> {
	let extends_room_state = sole_extremity
		&& incoming_pdu.state_key().is_some()
		&& self.is_room_state(room_id, compressed).await;

	let new_room_state = if extends_room_state {
		trace!("Extending room state.");
		self.services
			.state
			.compressed_state_after(incoming_pdu, compressed)
			.await
	} else {
		let incoming_state = self
			.incoming_state(incoming_pdu, state_before)
			.await;

		trace!("Resolving new room state.");
		self.resolve_state(room_id, room_version, incoming_state)
			.debug_boxed() // size firewall
			.await?
	};

	trace!("Saving new room state.");
	let HashSetCompressStateEvent { shortstatehash, added, removed } = self
		.services
		.state_compressor
		.save_state(room_id, new_room_state)
		.await?;

	debug!(
		?shortstatehash,
		added = added.len(),
		removed = removed.len(),
		"Preparing new room state."
	);
	self.services
		.state
		.prepare_force_state(room_id, &added, state_lock)
		.await?;

	Ok(shortstatehash)
}

/// Checks whether a compressed state is the room's current state.
///
/// The caller holds the room's state lock, so the answer holds until it
/// installs the next state. A failed read answers no, so the caller falls back
/// to state resolution.
#[implement(super::Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn is_room_state(&self, room_id: &RoomId, state: &CompressedState) -> bool {
	let Ok(shortstatehash) = self
		.services
		.state
		.get_room_shortstatehash(room_id)
		.await
	else {
		return false;
	};

	self.services
		.state_compressor
		.load_shortstatehash_info(shortstatehash)
		.await
		.is_ok_and(|layers| {
			layers
				.last()
				.is_some_and(|current| *current.full_state == *state)
		})
}

/// Returns the state after an event, the incoming fork its resolution takes.
///
/// A state event takes the cell under its state key; any other event leaves
/// the state as it was.
#[implement(super::Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn incoming_state(
	&self,
	incoming_pdu: &PduEvent,
	state_before: HashMap<u64, OwnedEventId>,
) -> HashMap<u64, OwnedEventId> {
	let entry = incoming_pdu
		.state_key()
		.map_async(async |state_key| {
			let event_type: StateEventType = incoming_pdu.event_type().to_cow_str().into();
			let shortstatekey = self
				.services
				.short
				.get_or_create_shortstatekey(&event_type, state_key)
				.await;

			(shortstatekey, incoming_pdu.event_id().to_owned())
		})
		.await;

	debug!(
		event_id = ?incoming_pdu.event_id(),
		shortstatekey = ?entry.as_ref().map(|(shortstatekey, _)| shortstatekey),
		state_before = state_before.len(),
		"Adding event to state."
	);

	with_entry(state_before, entry)
}

fn with_entry(
	mut state: HashMap<u64, OwnedEventId>,
	entry: Option<(u64, OwnedEventId)>,
) -> HashMap<u64, OwnedEventId> {
	if let Some((shortstatekey, event_id)) = entry {
		state.insert(shortstatekey, event_id);
	}

	state
}
