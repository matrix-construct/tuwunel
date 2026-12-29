//! Admits the events of a send_join response into the state a join starts from.
//!
//! An event is admitted only once every event it cites as authorization was
//! admitted, in whatever order the response lists them. The server that sent the
//! response is asked for each cited event that it left out.

use std::{
	collections::{HashMap, HashSet, hash_map::Entry},
	pin::pin,
	time::Duration,
};

use futures::{
	FutureExt, Stream, StreamExt, TryFutureExt, TryStreamExt, future::ready, stream::try_unfold,
};
use ruma::{
	CanonicalJsonObject, EventId, OwnedEventId, RoomId, RoomVersionId, ServerName,
	events::TimelineEventType, room_version_rules::RoomVersionRules,
};
use serde_json::value::RawValue as RawJsonValue;
use tokio::time::{Instant, sleep};
use tuwunel_core::{
	Err, Error, Result, boxed, debug_error, debug_warn, err, implement, info,
	utils::{
		IterStream, OptionExt, ReadyExt,
		stream::{BroadbandExt, TryReadyExt, TryWidebandExt, WidebandExt},
	},
	warn,
};
use tuwunel_database::Cork;
use tuwunel_matrix::{
	event::gen_event_id,
	pdu::Pdu,
	room::state::resolution::{AuthCheckOutcome, events::RoomCreateEvent},
};

use super::super::{Service, VerifiedPdu};
use crate::fetcher::{Op, Opts};

/// How many events one join may fetch beyond those its response lists.
///
/// A member takes one event for each replaced membership behind the current one,
/// seldom more than two, so this restores a few thousand members.
const FETCH_MAX: usize = 8192;
const FETCH_WIDTH: usize = 16;

/// How long the fetching may last, all rounds together.
///
/// Each round waits for the last, and a chain of replaced events takes a round
/// per event.
const FETCH_WINDOW: Duration = Duration::from_mins(1);

/// Pairs a verified send_join event with whether the response's `state` list
/// carried it.
type Candidate = (VerifiedPdu, bool);

/// An event read from a send_join response, or the ID of one refused here.
///
/// The ID is kept because a refused event must not be fetched.
type Received = Result<Candidate, OwnedEventId>;

/// The admitted state events of a send_join response, by short state key.
///
/// A join replaces the room's state with them.
type Snapshot = HashMap<u64, OwnedEventId>;

/// Pairs an admitted send_join event and its parsed form with whether the
/// `state` list carried it.
type Admitted = (OwnedEventId, Pdu, bool);

/// Holds the two event lists of one send_join response for ingestion.
pub(super) struct SendJoinEvents<'a> {
	pub(super) auth_chain: &'a [Box<RawJsonValue>],
	pub(super) state: &'a [Box<RawJsonValue>],

	/// Server that sent the response, and the only one its missing events are
	/// fetched from.
	pub(super) resident: &'a ServerName,

	/// When the join began, which bounds how long it may fetch.
	pub(super) began: Instant,
}

#[derive(Clone, Copy)]
struct Room<'a> {
	id: &'a RoomId,
	version_id: &'a RoomVersionId,
	rules: &'a RoomVersionRules,
	known_create: Option<&'a EventId>,
	implicit_create: Option<&'a OwnedEventId>,
	resident: &'a ServerName,
	began: Instant,
}

/// Tracks the events of one send_join response not yet admitted and the IDs
/// admitted so far.
///
/// A candidate waits under the first of its dependencies not yet admitted and
/// is woken to be checked again once that one is.
struct Admission<Incoming> {
	incoming: Incoming,
	waiting: HashMap<OwnedEventId, Vec<Candidate>>,
	woken: Vec<Candidate>,
	accepted: HashSet<OwnedEventId>,

	/// IDs the response listed, those of refused events included.
	listed: HashSet<OwnedEventId>,

	/// IDs it did not list, each fetched or tried once.
	asked: HashSet<OwnedEventId>,
	fetches: Option<Fetches>,

	/// Held while events are stored, never while waiting on the network.
	cork: Option<Cork>,
}

struct Fetches {
	began: Instant,
	window: Duration,
	rounds: usize,
	fetched: usize,
	expired: bool,
}

/// Admits each verified event once its auth dependencies have passed, returning
/// the state the response's `state` list names.
///
/// A stored event is not evidence that this response contains an authorized
/// chain, and the lists need not be in dependency order. A dependency missing
/// from both lists is fetched from the server that sent them, for authorization
/// only. An event naming a different create event than the room's, or a local
/// user's join sent by someone else, is dropped before admission, as are the
/// events depending on it. Two admitted state events for one state key fail the
/// response. State events left out of a successful response are counted in the
/// log.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all, fields(%room_id))]
pub(super) async fn ingest_send_join_events(
	&self,
	room_id: &RoomId,
	room_version_id: &RoomVersionId,
	room_version_rules: &RoomVersionRules,
	SendJoinEvents { auth_chain, state, resident, began }: SendJoinEvents<'_>,
) -> Result<Snapshot> {
	let received = state.len();

	info!(
		state = received,
		auth_chain = auth_chain.len(),
		"Going through send_join response events..."
	);

	let implicit_create = room_version_rules
		.authorization
		.room_create_event_id_as_room_id
		.then(|| room_id.as_event_id())
		.transpose()?;

	let known_create = self
		.services
		.event_handler
		.known_create_id(room_id, room_version_rules)
		.await?;

	let room = Room {
		id: room_id,
		version_id: room_version_id,
		rules: room_version_rules,
		known_create: known_create.as_deref(),
		implicit_create: implicit_create.as_ref(),
		resident,
		began,
	};

	let auth_events = self
		.verified_pdus(room, auth_chain, "auth_chain")
		.map_ok(|pdu| (pdu, false));

	let state_events = self
		.verified_pdus(room, state, "state")
		.map_ok(|pdu| (pdu, true));

	let incoming = auth_events
		.chain(state_events)
		.ready_and_then(|candidate| self.check_provenance(room, candidate))
		.fuse();

	let admission = Admission {
		incoming: pin!(incoming),
		waiting: HashMap::new(),
		woken: Vec::new(),
		accepted: HashSet::new(),
		listed: HashSet::new(),
		asked: HashSet::new(),
		fetches: None,
		cork: Some(self.services.db.cork_and_flush()),
	};

	let (snapshot, waiting) = self
		.admit_all(admission, room)
		.boxed() // query-depth firewall
		.await?;

	let left_out = received.saturating_sub(snapshot.len());

	log_left_out(room_id, received, left_out, waiting);

	Ok(snapshot)
}

/// Admits a response's events until none is left to read, wake or fetch.
///
/// Returns the state its `state` list names and how many events of that list
/// were still waiting for another at the end.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn admit_all<Incoming>(
	&self,
	mut admission: Admission<Incoming>,
	room: Room<'_>,
) -> Result<(Snapshot, usize)>
where
	Incoming: Stream<Item = Received> + Send + Unpin,
{
	let snapshot = try_unfold(&mut admission, async |admission| {
		let Some(candidate) = self.next_candidate(admission, room).await else {
			return Ok(None);
		};

		let admitted = admission
			.admissible(candidate, room.implicit_create)
			.map_async(|candidate| self.admit(candidate, room.version_id, room.rules))
			.map(|admitted| admitted.transpose().map(Option::flatten))
			.await?;

		if let Some((event_id, ..)) = &admitted {
			admission.accept(event_id);
		}

		Ok(Some((admitted, admission)))
	})
	.ready_try_filter_map(|admitted| {
		let Some((event_id, Pdu { kind, state_key: Some(state_key), .. }, true)) = admitted
		else {
			return Ok(None);
		};

		Ok(Some((kind, state_key, event_id)))
	})
	.wide_and_then(async |(kind, state_key, event_id)| {
		let shortstatekey = self
			.services
			.short
			.get_or_create_shortstatekey(&kind.to_cow_str().as_ref().into(), &state_key)
			.await?;

		Ok((shortstatekey, event_id))
	})
	.ready_try_fold(HashMap::new(), insert_state)
	.await;

	admission.log_fetches(room.id);

	Ok((snapshot?, admission.waiting_state()))
}

/// Takes the next candidate, fetching those the response left out once it has
/// none left to read or wake.
///
/// A round of fetching that brings nothing ends the admission: it could have
/// named no further event to fetch.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn next_candidate<Incoming>(
	&self,
	admission: &mut Admission<Incoming>,
	room: Room<'_>,
) -> Option<Candidate>
where
	Incoming: Stream<Item = Received> + Send + Unpin,
{
	if let Some(candidate) = admission.next().await {
		return Some(candidate);
	}

	let unlisted = admission.ask();

	if unlisted.is_empty() {
		return None;
	}

	let window = admission.begin_round(|| self.fetch_window(room.began));
	let fetched = self.fetch_unlisted(room, unlisted, window).await;

	admission.end_round(fetched.into_iter(), self.services.db.cork_and_flush());
	admission.woken.pop()
}

/// Takes a woken candidate first, then the next event of the response.
///
/// Draining the woken candidates before reading on keeps the events held in
/// memory to those already read.
#[implement(Admission, generics = "<Incoming>", params = "<Incoming>")]
async fn next(&mut self) -> Option<Candidate>
where
	Incoming: Stream<Item = Received> + Send + Unpin,
{
	match self.woken.pop() {
		| Some(candidate) => Some(candidate),
		| None => self.read().await,
	}
}

/// Reads on to the next event of the response that was not refused.
///
/// The ID of every event read is kept, so that none is fetched.
#[implement(Admission, generics = "<Incoming>", params = "<Incoming>")]
async fn read(&mut self) -> Option<Candidate>
where
	Incoming: Stream<Item = Received> + Send + Unpin,
{
	self.incoming
		.by_ref()
		.filter_map(|received| {
			let (Ok(((event_id, ..), _)) | Err(event_id)) = &received;

			self.listed.insert(event_id.clone());
			ready(received.ok())
		})
		.next()
		.await
}

/// Names the events to fetch next, marking each as asked for.
///
/// Over all rounds it names no more than [`FETCH_MAX`].
#[implement(Admission, generics = "<Incoming>", params = "<Incoming>")]
fn ask(&mut self) -> Vec<OwnedEventId> {
	let left = FETCH_MAX.saturating_sub(self.asked.len());
	let unlisted: Vec<_> = self.unlisted().take(left).cloned().collect();

	self.asked.extend(unlisted.iter().cloned());
	unlisted
}

/// Names the events that candidates wait for, neither listed by the response nor
/// asked for yet.
///
/// An event it did list was refused, or waits for another itself.
#[implement(Admission, generics = "<Incoming>", params = "<Incoming>")]
fn unlisted(&self) -> impl Iterator<Item = &OwnedEventId> {
	self.waiting
		.keys()
		.filter(|id| !self.listed.contains(*id))
		.filter(|id| !self.asked.contains(*id))
}

/// Counts a round of fetching and lets the cork go for its duration.
///
/// Returns how long the round may take. The first round opens the window that
/// all of them share.
#[implement(Admission, generics = "<Incoming>", params = "<Incoming>")]
fn begin_round<Window>(&mut self, window: Window) -> Duration
where
	Window: FnOnce() -> Duration,
{
	self.cork = None;

	self.fetches
		.get_or_insert_with(|| Fetches {
			began: Instant::now(),
			window: window(),
			rounds: 0,
			fetched: 0,
			expired: false,
		})
		.count_round()
		.remaining()
}

#[implement(Fetches)]
fn count_round(&mut self) -> &Self {
	self.rounds = self.rounds.saturating_add(1);
	self
}

#[implement(Fetches)]
#[inline]
fn remaining(&self) -> Duration { self.window.saturating_sub(self.began.elapsed()) }

/// Returns how long a join begun at `began` may fetch from now on.
///
/// That is at most [`FETCH_WINDOW`]. It ends sooner once the join has taken half
/// the time its client's request may take, so that a slow join still answers.
#[implement(Service)]
fn fetch_window(&self, began: Instant) -> Duration {
	let half_a_request = self
		.services
		.config
		.http
		.request_timeout
		.saturating_mul(500);

	Duration::from_millis(half_a_request)
		.saturating_sub(began.elapsed())
		.min(FETCH_WINDOW)
}

/// Fetches the events a response left out from the server that sent it.
///
/// Each passes the checks the response's own events do. Unavailable, invalid
/// and unfinished events are omitted.
#[implement(Service)]
// query-depth firewall
#[boxed]
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		events = unlisted.len(),
	),
)]
async fn fetch_unlisted(
	&self,
	room: Room<'_>,
	unlisted: Vec<OwnedEventId>,
	window: Duration,
) -> Vec<Candidate> {
	unlisted
		.into_iter()
		.stream()
		.broadn_filter_map(FETCH_WIDTH, async |event_id| {
			self.fetch_candidate(room, event_id)
				.inspect_err(|error| debug_warn!(%error, "Failed to fetch an auth event."))
				.map(|fetched| self.check_provenance(room, fetched.ok()?).ok())
				.await
		})
		.take_until(sleep(window))
		.collect()
		.await
}

#[implement(Service)]
#[tracing::instrument(
	level = "trace",
	skip_all,
	fields(
		%event_id,
	),
)]
async fn fetch_candidate(&self, room: Room<'_>, event_id: OwnedEventId) -> Result<Candidate> {
	let opts = Opts::new(Op::AuthEvent, room.id.to_owned())
		.event_id(event_id)
		.room_version(room.version_id.clone())
		.candidates([room.resident.to_owned()]);

	let outcome = self.services.fetcher.fetch(opts).await?;
	let pdu: &RawJsonValue = serde_json::from_slice(&outcome.bytes)?;

	self.verified_pdu(room.id, room.version_id, room.rules, pdu)
		.map_ok(|pdu| (pdu, false))
		.await
}

#[implement(Service)]
fn check_provenance(&self, room: Room<'_>, candidate: Candidate) -> Received {
	let ((event_id, pdu, ..), _) = &candidate;
	let checked = self
		.services
		.event_handler
		.check_event_provenance(pdu, room.rules, room.known_create)
		.inspect_err(|error| debug_warn!(?event_id, %error, "Refused send_join event."));

	match checked {
		| Ok(()) => Ok(candidate),
		| Err(_) => Err(candidate.0.0),
	}
}

#[implement(Admission, generics = "<Incoming>", params = "<Incoming>")]
fn end_round<Fetched>(&mut self, fetched: Fetched, cork: Cork)
where
	Fetched: ExactSizeIterator<Item = Candidate>,
{
	self.cork = Some(cork);

	if let Some(fetches) = self.fetches.as_mut() {
		fetches.end_round(fetched.len());
	}

	self.woken.extend(fetched);
}

#[implement(Fetches)]
fn end_round(&mut self, fetched: usize) {
	self.fetched = self.fetched.saturating_add(fetched);
	self.expired = self.remaining().is_zero();
}

/// Returns a candidate whose dependencies were all admitted, parking any other
/// under the first one missing.
#[implement(Admission, generics = "<Incoming>", params = "<Incoming>")]
fn admissible(
	&mut self,
	candidate: Candidate,
	implicit_create: Option<&OwnedEventId>,
) -> Option<Candidate> {
	let ((_, pdu, ..), _) = &candidate;
	let Some(missing) = self.missing(pdu, implicit_create) else {
		return Some(candidate);
	};

	self.waiting
		.entry(missing)
		.or_default()
		.push(candidate);

	None
}

/// Returns the first dependency of an event not yet admitted.
///
/// A create event depends on nothing. In room versions that derive the room ID
/// from the create event, every other event also depends on it.
#[implement(Admission, generics = "<Incoming>", params = "<Incoming>")]
fn missing(&self, pdu: &Pdu, implicit_create: Option<&OwnedEventId>) -> Option<OwnedEventId> {
	if pdu.kind == TimelineEventType::RoomCreate {
		return None;
	}

	pdu.auth_events
		.iter()
		.chain(implicit_create)
		.find(|id| !self.accepted.contains(*id))
		.cloned()
}

/// Checks a candidate whose dependencies were all admitted, storing it as an
/// outlier when the rules allow it.
///
/// A denied event is dropped. A create event that is denied or names another
/// room version fails the response, as does an auth event that cannot be read;
/// every auth event was admitted and stored first, so a missing one is a
/// storage failure.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn admit(
	&self,
	((event_id, pdu, value, verified), in_state): Candidate,
	room_version_id: &RoomVersionId,
	room_version_rules: &RoomVersionRules,
) -> Result<Option<Admitted>> {
	let allowed = match self
		.services
		.event_handler
		.auth_check_by_auth_events(&pdu, room_version_rules)
		.await
		.map_err(|error| match error {
			| error if !error.is_missing() => error,
			| _ => err!(Database("An admitted auth event of {event_id} is missing.")),
		})? {
		| AuthCheckOutcome::Allow => true,
		| AuthCheckOutcome::Deny(error) => {
			debug_warn!(?event_id, %error, "Rejected send_join event.");
			false
		},
	};

	if pdu.kind == TimelineEventType::RoomCreate
		&& !(allowed
			&& RoomCreateEvent::new(&pdu)
				.room_version()
				.is_ok_and(|version| version == *room_version_id))
	{
		return Err!(BadServerResponse("Invalid create event for the send_join room version."));
	}

	if !allowed {
		return Ok(None);
	}

	self.services
		.timeline
		.add_verified_outlier(&event_id, &value, &verified)
		.await;

	Ok(Some((event_id, pdu, in_state)))
}

#[implement(Admission, generics = "<Incoming>", params = "<Incoming>")]
fn accept(&mut self, event_id: &EventId) {
	let (event_id, children) = self
		.waiting
		.remove_entry(event_id)
		.unwrap_or_else(|| (event_id.to_owned(), Vec::new()));

	self.woken.extend(children);
	self.accepted.insert(event_id);
}

#[implement(Admission, generics = "<Incoming>", params = "<Incoming>")]
fn waiting_state(&self) -> usize {
	self.waiting
		.values()
		.flatten()
		.filter(|(_, in_state)| *in_state)
		.count()
}

/// Logs what a join fetched beyond its response, if it fetched at all.
///
/// `missing` counts the events it set out to fetch, `fetched` those that passed
/// verification, and `bound` names the limit that ended the fetching early.
#[implement(Admission, generics = "<Incoming>", params = "<Incoming>")]
fn log_fetches(&self, room_id: &RoomId) {
	let Some(fetches) = &self.fetches else {
		return;
	};

	let admitted = self.asked.intersection(&self.accepted).count();
	let bound = match () {
		| () if fetches.expired => "time",
		| () if self.unlisted().next().is_some() => "count",
		| () => "none",
	};

	info!(
		%room_id,
		missing = self.asked.len(),
		fetched = fetches.fetched,
		admitted,
		rounds = fetches.rounds,
		elapsed = ?fetches.began.elapsed(),
		bound,
		"Fetched auth events the send_join response left out."
	);
}

/// Logs how many of a response's state events a join left out, if any.
///
/// It is a warning only when some still lack an admitted dependency. An old room
/// ordinarily has some that no longer verify.
fn log_left_out(room_id: &RoomId, received: usize, left_out: usize, waiting: usize) {
	match (left_out, waiting) {
		| (0, _) => {},
		| (_, 0) => info!(
			%room_id, received, left_out, waiting,
			"The join left out some of the state events it received."
		),
		| _ => warn!(
			%room_id, received, left_out, waiting,
			"The join left out state events whose auth events were not all admitted. Members may \
			 be missing from the room here."
		),
	}
}

/// Adds an admitted state event to the snapshot, failing when a different
/// event already holds its state key.
///
/// The same event again is no conflict: an honest response can list one event
/// in both lists.
fn insert_state(
	mut state: Snapshot,
	(shortstatekey, event_id): (u64, OwnedEventId),
) -> Result<Snapshot> {
	match state.entry(shortstatekey) {
		| Entry::Occupied(entry) if *entry.get() == event_id => {},
		| Entry::Vacant(entry) => {
			entry.insert(event_id);
		},
		| Entry::Occupied(entry) => {
			let held = entry.get();

			return Err!(BadServerResponse(
				"send_join state names both {held} and {event_id} for one state key."
			));
		},
	}

	Ok(state)
}

/// Verifies the events of one send_join response list.
///
/// The events come back in their response order, each in the form this server
/// stores it. One that fails comes back as its ID, or not at all when it has
/// none. The list's name labels the log of a failing event.
#[implement(Service)]
fn verified_pdus<'a>(
	&'a self,
	room: Room<'a>,
	pdus: &'a [Box<RawJsonValue>],
	list: &'static str,
) -> impl Stream<Item = Result<VerifiedPdu, OwnedEventId>> + Send + 'a {
	let log = move |error: &Error| debug_error!(?error, list, "Invalid send_join event.");

	pdus.iter()
		.stream()
		.wide_then(move |pdu| {
			self.verified_pdu(room.id, room.version_id, room.rules, pdu)
				.inspect_err(log)
				.map_err(|_| refused_id(pdu, room.version_id))
		})
		.ready_filter_map(|verified| match verified {
			| Ok(pdu) => Some(Ok(pdu)),
			| Err(event_id) => event_id.map(Err),
		})
}

/// Derives the ID of an event that failed verification.
///
/// It logs nothing, as the failure was logged already.
fn refused_id(pdu: &RawJsonValue, room_version_id: &RoomVersionId) -> Option<OwnedEventId> {
	serde_json::from_str(pdu.get())
		.ok()
		.and_then(|value: CanonicalJsonObject| gen_event_id(&value, room_version_id).ok())
}

#[cfg(test)]
mod tests;
