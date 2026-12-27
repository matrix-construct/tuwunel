//! Sticky durations over the hour that an event may stay sticky.
//!
//! The event is signed with the duration its sender asked for, which peers check
//! and order by. The hour bounds only how long servers offer it.

use reqwest::Method;
use serde_json::{Value, json, to_value};
use tuwunel_core::{Result, err, ruma::RoomId};
use tuwunel_service::Services;

use super::{
	DURATION, ONE_EVENT, STICKY_KEY, TTL, UNSTABLE,
	client::{Client, field},
	find, invalid_param,
	latest::latest,
	released::{EVENT_TYPE, PARAMETER, RELEASED_KEY, REMAINING},
	require::require,
	sync::joined_room,
};

const HOUR_MS: u64 = 3_600_000;
const LONG_MS: u64 = 2 * HOUR_MS;

// One more than the largest integer an event can carry.
const UNSIGNABLE_MS: u64 = 1 << 53;

/// A duration over an hour is signed as the client asked for it.
///
/// Only the expiry is bounded, so a copy never has more than an hour left. A
/// duration no event can carry is refused.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn long_duration_is_signed_as_asked(
	services: &Services,
	alice: &Client<'_>,
	room: &RoomId,
) -> Result {
	for name in [DURATION, PARAMETER] {
		let path = format!("rooms/{room}/send/{EVENT_TYPE}/long-{name}?{name}={LONG_MS}");

		alice.put_event(&path, &json!({})).await?;
		signed_as_asked(services, alice, room).await?;

		let path = format!("{path}&org.matrix.msc4140.delay=60000").replace("/long-", "/delay-");
		let scheduled = alice.put(&path, &json!({})).await?;

		fire(alice, &scheduled).await?;
		signed_as_asked(services, alice, room).await?;

		let path = format!("rooms/{room}/delayed_event/{EVENT_TYPE}/body-{name}");
		let body = json!({ "delay_ms": 60_000, "content": {}, name: LONG_MS });
		let scheduled = alice
			.request(Method::PUT, &alice.client_url(UNSTABLE, &path), &body)
			.await?
			.json()
			.await?;

		fire(alice, &scheduled).await?;
		signed_as_asked(services, alice, room).await?;

		let path = format!("rooms/{room}/send/{EVENT_TYPE}/over-{name}?{name}={UNSIGNABLE_MS}");
		let refused = alice
			.request(Method::PUT, &alice.url(&path), &json!({}))
			.await?;

		require(invalid_param(refused).await?, "a duration no event can carry was accepted")?;
	}

	Ok(())
}

/// The room's newest event carries the long duration under both names, in
/// storage and in the sticky section.
///
/// The section leaves out what the timeline holds, so a message is sent first to
/// push the event out of it.
#[tracing::instrument(level = "debug", skip_all)]
async fn signed_as_asked(services: &Services, alice: &Client<'_>, room: &RoomId) -> Result {
	let event_id = latest(services, room).await?;
	let stored = to_value(services.timeline.get_pdu_json(&event_id).await?)?;

	require(has_long_duration(&stored), "a long duration was not signed as asked")?;

	let later = format!("after-{event_id}");

	alice.send_text(room, &later, "text").await?;

	let sync = alice
		.get(&format!("sync?timeout=0&filter={ONE_EVENT}"))
		.await?;

	let copy = find(&joined_room(&sync, room)?[RELEASED_KEY]["events"], &event_id)
		.ok_or_else(|| err!("the section omitted the sticky event {event_id}"))?;

	let unsigned = &copy["unsigned"];
	let remaining = unsigned[REMAINING].as_u64();

	require(has_long_duration(copy), "a client's copy lacks the long duration")?;
	require(unsigned[TTL] == unsigned[REMAINING], "the two remaining times differ")?;
	require(
		remaining.is_some_and(|remaining| remaining > 0 && remaining <= HOUR_MS),
		"an event stays sticky for more than an hour",
	)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn fire(alice: &Client<'_>, scheduled: &Value) -> Result {
	let action = format!("delayed_events/{}/send", field(scheduled, "delay_id")?);

	alice
		.post_json(&alice.client_url(UNSTABLE, &action), &json!({}))
		.await
		.map(drop)
}

fn has_long_duration(event: &Value) -> bool {
	let sticky = json!({ "duration_ms": LONG_MS });

	event[RELEASED_KEY] == sticky && event[STICKY_KEY] == sticky
}
