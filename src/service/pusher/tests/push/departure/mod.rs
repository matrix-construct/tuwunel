//! A local member's departure owes the member a badge, since the member's
//! badge no longer counts the room.
//!
//! An event making the member leave or banning them stages the badge in the
//! event's write; a standalone departure queues it once its own write commits.

use std::{
	iter::once,
	pin::pin,
	sync::{Arc, OnceLock},
	task::{Wake, Waker},
};

use ruma::{
	CanonicalJsonObject, OwnedEventId, OwnedUserId, RoomId, UserId, event_id,
	events::room::member::MembershipState, room_id,
};
use serde::Deserialize;
use serde_json::{from_value, json};
use tuwunel_core::{Result, config::Figment};
use tuwunel_matrix::pdu::{PduEvent, RawPduId};

use super::{
	RECIPIENT_HTTP, alice, badge_after, bob, build, http_pusher, queue_prefix, queue_rows,
	room_with,
};
use crate::{
	Services,
	test_utils::{fixture, membership, membership_update, pdu_json, poll_once, with_state_key},
};

/// Records whether a user's pusher has a badge queued when an event's row is
/// first written.
///
/// A badge in the event's own write is queued by then; one queued in a later
/// write is not.
struct BadgedAtRow {
	services: Arc<Services>,
	event: OwnedEventId,
	user: OwnedUserId,
	pushkey: &'static str,
	badged: OnceLock<bool>,
}

/// A kick of a local member queues exactly one badge for the member.
///
/// The badge rides the kick's own write.
#[tokio::test]
async fn a_kick_stages_its_targets_badge_in_its_write() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, alice, bob) = (room_id!("!kick:localhost"), alice(), bob());

	bob_with_pusher(services, room).await?;

	let state_lock = services.state.mutex.lock(room).await;
	let kick = membership(bob, MembershipState::Leave);
	let (pdu, json) = build(services, kick, alice, room, &state_lock).await?;
	let probe = Arc::new(BadgedAtRow {
		services: services.clone(),
		event: pdu.event_id.clone(),
		user: bob.to_owned(),
		pushkey: RECIPIENT_HTTP,
		badged: OnceLock::new(),
	});

	let watcher = pin!(services.db["eventid_pduid"].watch_raw_prefix_once(&pdu.event_id));

	assert!(poll_once(watcher, &Waker::from(probe.clone())).is_pending());

	services
		.timeline
		.append_pdu(&pdu, json, once(pdu.event_id.as_ref()), None, &state_lock)
		.await?;

	assert_eq!(probe.badged.get(), Some(&true), "the member's badge rode the kick's write");
	assert_eq!(badges(services, bob, RECIPIENT_HTTP).await, 1, "the member's one badge");

	Ok(())
}

/// A kick whose content does not decode owes the member no badge.
///
/// The failed preparation skips the transition, and with it the departure the
/// member's badge follows.
#[tokio::test]
async fn an_undecodable_kick_owes_the_member_no_badge() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, alice, bob) = (room_id!("!undecodable:localhost"), alice(), bob());

	bob_with_pusher(services, room).await?;

	let state_lock = services.state.mutex.lock(room).await;
	let content = json!({ "membership": "leave", "is_direct": 7 });
	let event = pdu_json(event_id!("$undecodablekick"), room, alice, "m.room.member", &content);
	let event = with_state_key(event, bob.as_str());
	let json = CanonicalJsonObject::deserialize(&event)?;
	let pdu: PduEvent = from_value(event)?;
	let appended = services
		.timeline
		.append_pdu(&pdu, json, once(pdu.event_id.as_ref()), None, &state_lock)
		.await;

	assert!(appended.is_err(), "the decode error returned");
	assert_eq!(badges(services, bob, RECIPIENT_HTTP).await, 0, "and no badge for the member");

	Ok(())
}

/// A member's own departure stages one badge per pushkey.
///
/// The badge its reset owes also drops the room it left, so the departure owes
/// no second one.
#[tokio::test]
async fn a_self_leave_stages_one_badge_per_pushkey() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, bob) = (room_id!("!leave:localhost"), bob());

	bob_with_pusher(services, room).await?;

	let state_lock = services.state.mutex.lock(room).await;

	services
		.timeline
		.build_and_append_pdu(membership(bob, MembershipState::Leave), bob, room, &state_lock)
		.await?;

	assert_eq!(badges(services, bob, RECIPIENT_HTTP).await, 1, "one badge for the pushkey");

	Ok(())
}

/// A local member's standalone departure queues the member's badge.
///
/// The departure is outside any event's append, so the badge is queued once
/// its own write commits.
#[tokio::test]
async fn a_standalone_departure_queues_the_members_badge() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, bob) = (room_id!("!standalone:localhost"), bob());

	bob_with_pusher(services, room).await?;

	let count = services.globals.next_count();
	let leave = membership_update(room, bob, MembershipState::Leave, *count);

	services
		.state_cache
		.update_membership(leave)
		.await?;

	drop(count);

	assert_eq!(badges(services, bob, RECIPIENT_HTTP).await, 1, "the member's badge queued");

	Ok(())
}

/// Creates `room` with Alice and Bob joined, then gives Bob an HTTP pusher.
///
/// The pusher comes after the joins, so no badge is queued for it before the
/// test's departure.
async fn bob_with_pusher(services: &Services, room: &RoomId) -> Result {
	room_with(services, room, alice(), &[bob()]).await?;
	http_pusher(services, bob(), RECIPIENT_HTTP);

	Ok(())
}

/// Counts the badge rows queued for the user's pushkey.
///
/// A badge row holds the single byte `0x03`.
async fn badges(services: &Services, user: &UserId, pushkey: &str) -> usize {
	queue_rows(services, &queue_prefix(user, pushkey))
		.await
		.iter()
		.filter(|(_, value)| value.as_slice().eq(&[0x03]))
		.count()
}

impl Wake for BadgedAtRow {
	fn wake(self: Arc<Self>) { self.wake_by_ref(); }

	fn wake_by_ref(self: &Arc<Self>) {
		let Self { services, event, user, pushkey, .. } = &**self;
		let badged = services.db["eventid_pduid"]
			.get_blocking(event.as_bytes())
			.is_ok_and(|pdu_id| {
				let count = RawPduId::from(&*pdu_id)
					.pdu_count()
					.into_unsigned();

				badge_after(services, user, pushkey, count)
			});

		self.badged.set(badged).ok();
	}
}
