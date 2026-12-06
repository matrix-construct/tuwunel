//! These probes check which rows are readable at a write's first
//! notification during an append.
//!
//! A probe reads while the notifying write is the newest. A read after the
//! append returns could also see a later write, and pass a test whose first
//! write left a row out.

use std::{
	iter::once,
	pin::Pin,
	sync::{Arc, OnceLock},
	task::{Wake, Waker},
	time::Duration,
};

use futures::future::BoxFuture;
use http::StatusCode;
use ruma::{CanonicalJsonObject, EventId, OwnedEventId, RoomId, UserId, api::error::ErrorKind};
use serde::Serialize;
use serde_json::{Value, from_value, json};
use tuwunel_core::{Error, Result};
use tuwunel_matrix::pdu::{PduEvent, RawPduId};

use super::RoomMutexGuard;
use crate::{
	Services,
	test_utils::{pdu_json, poll_once},
};

/// A row probe's predicate that asks for the mapping alone.
pub(super) type Mapped = fn(&Services, RawPduId) -> bool;

pub(super) type Probe<Predicate> = Arc<Rows<Predicate>>;

/// How long a test lets an operation run before it counts it as waiting.
///
/// An operation still pending at the deadline is taken to wait for the lock
/// the test holds.
pub(super) const PARKED: Duration = Duration::from_millis(200);

/// At the first notification, records whether the event's mapping is readable
/// and the relation rows at that position satisfy the test's predicate.
///
/// The mapping supplies the position the row keys hold, which the test cannot
/// know before the event's count is taken. The predicate runs while the
/// notifying write is the newest; a read after the append returns could also
/// see a later write.
pub(super) struct Rows<Predicate> {
	services: Arc<Services>,
	event: OwnedEventId,
	predicate: Predicate,
	pub(super) readable: OnceLock<bool>,
}

#[derive(Serialize)]
pub(super) struct ThreadRelation<'a> {
	rel_type: &'static str,
	event_id: &'a EventId,
}

impl<Predicate> Wake for Rows<Predicate>
where
	Predicate: Fn(&Services, RawPduId) -> bool + Send + Sync + 'static,
{
	fn wake(self: Arc<Self>) { self.wake_by_ref(); }

	fn wake_by_ref(self: &Arc<Self>) {
		let Self { services, event, predicate, .. } = &**self;
		let readable = services.db["eventid_pduid"]
			.get_blocking(event.as_bytes())
			.map(|id| RawPduId::from(&*id))
			.is_ok_and(|id| predicate(services, id));

		self.readable.set(readable).ok();
	}
}

pub(super) fn text(body: &str) -> Value { json!({ "msgtype": "m.text", "body": body }) }

pub(super) fn threaded<Body: Serialize>(root: &EventId, body: Body) -> Value {
	json!({ "msgtype": "m.text", "body": body, "m.relates_to": thread_relation(root) })
}

pub(super) fn thread_relation(root: &EventId) -> ThreadRelation<'_> {
	ThreadRelation { rel_type: "m.thread", event_id: root }
}

pub(super) fn rows_at_write<Predicate>(
	services: &Arc<Services>,
	event: &EventId,
	predicate: Predicate,
) -> Probe<Predicate> {
	Arc::new(Rows {
		services: services.clone(),
		event: event.to_owned(),
		predicate,
		readable: OnceLock::new(),
	})
}

/// Builds a probe that checks the event's mapping when woken, by the first
/// notification for a relation key.
///
/// A missing mapping exposes a relation written ahead of its event.
pub(super) fn mapped_at_write(services: &Arc<Services>, event: &EventId) -> Probe<Mapped> {
	rows_at_write(services, event, |_, _| true)
}

/// Polls `watcher` once with `probe` as its waker, which must find it pending.
///
/// Registered before the append starts, the probe runs at the first notification
/// of the write it watches, while that write is the newest.
pub(super) fn arm_watcher<Watch, Probe>(watcher: Pin<&mut Watch>, probe: &Arc<Probe>)
where
	Watch: Future,
	Probe: Wake + Send + Sync + 'static,
{
	assert!(
		poll_once(watcher, &Waker::from(probe.clone())).is_pending(),
		"the watcher is armed"
	);
}

pub(super) async fn append(
	services: &Services,
	pdu: &PduEvent,
	json: CanonicalJsonObject,
	state_lock: &RoomMutexGuard,
) -> Result<RawPduId> {
	services
		.timeline
		.append_pdu(pdu, json, once(pdu.event_id.as_ref()), None, state_lock)
		.await
}

/// Builds a message whose event ID the caller supplies.
///
/// A hashed ID derives from the event's content, so a test choosing the ID lets
/// the content name the event itself.
pub(super) fn message_with_id(
	event_id: &EventId,
	room: &RoomId,
	sender: &UserId,
	content: &Value,
) -> Result<(PduEvent, CanonicalJsonObject)> {
	let event = pdu_json(event_id, room, sender, "m.room.message", content);

	Ok((from_value(event.clone())?, from_value(event)?))
}

pub(super) fn readable(services: &Services, map: &str, key: &[u8]) -> bool {
	services.db[map].exists_blocking(key).is_ok()
}

pub(super) fn kind(error: &Error) -> (StatusCode, ErrorKind) {
	(error.status_code(), error.kind())
}

/// Arms a watcher on each row, its probe reading `event`'s mapping at the row's
/// first notification.
///
/// The watchers stay armed until the caller drops them, once the append has
/// returned.
pub(super) fn mapping_probes<'a>(
	services: &'a Arc<Services>,
	event: &EventId,
	rows: &'a [(&str, Vec<u8>)],
) -> (Vec<Probe<Mapped>>, Vec<BoxFuture<'a, ()>>) {
	let probes: Vec<_> = rows
		.iter()
		.map(|_| mapped_at_write(services, event))
		.collect();

	let armed = rows
		.iter()
		.zip(&probes)
		.map(|((map, key), probe)| -> BoxFuture<'a, ()> {
			let mut watcher = Box::pin(services.db[*map].watch_raw_prefix_once(key));

			arm_watcher(watcher.as_mut(), probe);
			watcher
		})
		.collect();

	(probes, armed)
}

/// Asserts each row's probe read the mapping at the row's first notification.
///
/// `probes` must be the ones [`mapping_probes`] built for `rows`, in their order.
pub(super) fn assert_mapped(rows: &[(&str, Vec<u8>)], probes: &[Probe<Mapped>]) {
	for ((map, _), probe) in rows.iter().zip(probes) {
		assert_eq!(probe.readable.get(), Some(&true), "its mapping with its {map} write");
	}
}
