//! Admits the events of a send_join response into the state a join starts from.
//!
//! An event is admitted only once every event it cites as authorization was
//! admitted from the same response, in whatever order the response lists them.

use std::{
	collections::{HashMap, HashSet, hash_map::Entry},
	pin::pin,
};

use futures::{FutureExt, Stream, StreamExt, TryStreamExt, stream::try_unfold};
use ruma::{
	EventId, OwnedEventId, RoomId, RoomVersionId, events::TimelineEventType,
	room_version_rules::RoomVersionRules,
};
use serde_json::value::RawValue as RawJsonValue;
use tuwunel_core::{
	Err, Result, debug_error, debug_warn, err, implement, info,
	utils::{
		IterStream, OptionExt, ReadyExt,
		stream::{TryReadyExt, TryWidebandExt, WidebandExt},
	},
	warn,
};
use tuwunel_matrix::{
	pdu::Pdu,
	room::state::resolution::{AuthCheckOutcome, events::RoomCreateEvent},
};

use super::super::{Service, VerifiedPdu};

/// Pairs a verified send_join event with whether the response's `state` list
/// carried it.
type Candidate = (VerifiedPdu, bool);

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
}

/// Admits each verified event once its auth dependencies from this response
/// have passed, returning the state the response's `state` list names.
///
/// A stored event is not evidence that this response contains an authorized
/// chain, and the lists need not be in dependency order. An event naming a
/// different create event than the room's, or a local user's join sent by
/// someone else, is dropped before admission, as are the events depending on
/// it. Two admitted state events for one state key fail the response. State
/// events left out of a successful response are counted in the log.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all, fields(%room_id))]
pub(super) async fn ingest_send_join_events(
	&self,
	room_id: &RoomId,
	room_version_id: &RoomVersionId,
	room_version_rules: &RoomVersionRules,
	SendJoinEvents { auth_chain, state }: SendJoinEvents<'_>,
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
		.known_create_id(room_id)
		.await?;

	let auth_events = self
		.verified_pdus(room_id, room_version_id, room_version_rules, auth_chain, "auth_chain")
		.map(|pdu| (pdu, false));

	let state_events = self
		.verified_pdus(room_id, room_version_id, room_version_rules, state, "state")
		.map(|pdu| (pdu, true));

	let incoming = auth_events
		.chain(state_events)
		.ready_filter(|((event_id, pdu, ..), _)| {
			self.services
				.event_handler
				.check_event_provenance(pdu, room_version_rules, known_create.as_deref())
				.inspect_err(|error| debug_warn!(?event_id, %error, "Refused send_join event."))
				.is_ok()
		});

	let admission = Admission {
		incoming: pin!(incoming),
		waiting: HashMap::new(),
		woken: Vec::new(),
		accepted: HashSet::new(),
	};

	let _cork = self.services.db.cork_and_flush();

	let (snapshot, waiting) = self
		.admit_all(admission, room_version_id, room_version_rules, implicit_create.as_ref())
		.boxed() // query-depth firewall
		.await?;

	let left_out = received.saturating_sub(snapshot.len());

	log_left_out(room_id, received, left_out, waiting);

	Ok(snapshot)
}

/// Admits a response's events until none is left to read or wake.
///
/// Returns the state its `state` list names and how many events of that list
/// were still waiting for another at the end.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn admit_all<Incoming>(
	&self,
	mut admission: Admission<Incoming>,
	room_version_id: &RoomVersionId,
	room_version_rules: &RoomVersionRules,
	implicit_create: Option<&OwnedEventId>,
) -> Result<(Snapshot, usize)>
where
	Incoming: Stream<Item = Candidate> + Send + Unpin,
{
	let snapshot = try_unfold(&mut admission, async |admission| {
		let Some(candidate) = admission.next().await else {
			return Ok(None);
		};

		let admitted = admission
			.admissible(candidate, implicit_create)
			.map_async(|candidate| self.admit(candidate, room_version_id, room_version_rules))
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
	.await?;

	Ok((snapshot, admission.waiting_state()))
}

/// Takes a woken candidate first, then the next event of the response.
///
/// Draining the woken candidates before reading on keeps the events held in
/// memory to those already read.
#[implement(Admission, generics = "<Incoming>", params = "<Incoming>")]
async fn next(&mut self) -> Option<Candidate>
where
	Incoming: Stream<Item = Candidate> + Unpin,
{
	match self.woken.pop() {
		| Some(candidate) => Some(candidate),
		| None => self.incoming.next().await,
	}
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

/// Verifies the events of one send_join response list, dropping each that fails.
///
/// The events come back in their response order, each in the form this server
/// stores it. The list's name labels the log of a failing event.
#[implement(Service)]
fn verified_pdus<'a>(
	&'a self,
	room_id: &'a RoomId,
	room_version_id: &'a RoomVersionId,
	room_version_rules: &'a RoomVersionRules,
	pdus: &'a [Box<RawJsonValue>],
	list: &'static str,
) -> impl Stream<Item = VerifiedPdu> + Send + 'a {
	pdus.iter()
		.stream()
		.wide_then(|pdu| self.verified_pdu(room_id, room_version_id, room_version_rules, pdu))
		.inspect_err(move |error| debug_error!(?error, list, "Invalid send_join event."))
		.ready_filter_map(Result::ok)
}
