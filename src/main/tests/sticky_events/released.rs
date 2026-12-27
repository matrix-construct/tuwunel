//! Sticky events under the names Matrix 1.20 released.
//!
//! Some clients and servers still use the unstable names, so these cases look for
//! both.

use reqwest::{Method, Response};
use serde_json::{Value, from_value, json, to_value};
use tuwunel_core::{
	Result, err,
	ruma::{EventId, OwnedEventId, RoomId, UserId},
};
use tuwunel_service::Services;

use super::{
	DURATION, DURATION_MS, ONE_EVENT, STICKY_KEY, TTL, UNSTABLE,
	client::{Client, accepted, field, register},
	deliver, find, invalid_param,
	require::require,
	sign::sign,
	sticky_text,
	sync::joined_room,
};

const IVY: &str = "sticky-events-ivy-token-0000000000";
const JUDE: &str = "sticky-events-jude-token-000000000";
pub(super) const RELEASED_KEY: &str = "sticky";
pub(super) const REMAINING: &str = "sticky_duration_remaining_ms";
pub(super) const PARAMETER: &str = "sticky_duration_ms";

// Any member may send one, and the server asks nothing of its content.
pub(super) const EVENT_TYPE: &str = "org.example.event";

/// The released parameter makes an event sticky, wherever a client may send it.
///
/// That is on `/send`, there with the old query parameter for a delay, and in
/// the body of a scheduled event. It wins over the unstable one beside it, and
/// is refused where the unstable one is.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn released_parameter_is_accepted(
	services: &Services,
	alice: &Client<'_>,
	room: &RoomId,
) -> Result {
	let queries = [
		("parameter", format!("{PARAMETER}={DURATION_MS}")),
		("parameter-both", format!("{DURATION}=1000&{PARAMETER}={DURATION_MS}")),
	];

	for (txn_id, query) in &queries {
		let path = format!("rooms/{room}/send/{EVENT_TYPE}/{txn_id}?{query}");
		let event_id = alice.put_event(&path, &json!({})).await?;

		signed_with_both_names(services, &event_id).await?;
	}

	let zero = alice.url(&format!("rooms/{room}/send/{EVENT_TYPE}/zero?{PARAMETER}=0"));
	let zero = alice
		.request(Method::PUT, &zero, &json!({}))
		.await?;

	require(invalid_param(zero).await?, "a zero duration was accepted")?;

	for (txn_id, query) in &queries {
		let path = format!(
			"rooms/{room}/send/{EVENT_TYPE}/delayed-{txn_id}?org.matrix.msc4140.delay=60000&\
			 {query}"
		);

		let scheduled = alice
			.put(&path, &json!({ "label": path }))
			.await?;

		fires_sticky(alice, room, &scheduled, &path).await?;
	}

	let released = json!({
		"delay_ms": 60_000,
		"content": { "label": "body" },
		PARAMETER: DURATION_MS,
	});

	let both = json!({
		"delay_ms": 60_000,
		"content": { "label": "body-both" },
		DURATION: 1_000,
		PARAMETER: DURATION_MS,
	});

	for (label, body) in [("body", &released), ("body-both", &both)] {
		let scheduled = accepted(schedule(alice, room, label, body).await?).await?;

		fires_sticky(alice, room, &scheduled, label).await?;
	}

	let state = json!({
		"delay_ms": 60_000,
		"state_key": "",
		"content": {},
		PARAMETER: DURATION_MS,
	});

	let state = schedule(alice, room, "state", &state).await?;

	require(invalid_param(state).await?, "a sticky delayed state event was accepted")
}

/// Sends a scheduled event at once and finds it sticky in the timeline.
///
/// Its ID is unknown before it is sent, so the label in its content names it.
#[tracing::instrument(level = "debug", skip_all)]
async fn fires_sticky(
	client: &Client<'_>,
	room: &RoomId,
	scheduled: &Value,
	label: &str,
) -> Result {
	let action = format!("delayed_events/{}/send", field(scheduled, "delay_id")?);

	client
		.post_json(&client.client_url(UNSTABLE, &action), &json!({}))
		.await?;

	let sync = client.get("sync?timeout=0").await?;
	let sent = joined_room(&sync, room)?["timeline"]["events"]
		.as_array()
		.into_iter()
		.flatten()
		.find(|event| event["content"]["label"] == label)
		.ok_or_else(|| err!("the scheduled event {label} was not sent"))?;

	require(named_twice(sent), "a scheduled event was sent without its duration")
}

#[tracing::instrument(level = "debug", skip_all)]
async fn schedule(
	client: &Client<'_>,
	room: &RoomId,
	txn_id: &str,
	body: &Value,
) -> Result<Response> {
	let path = format!("rooms/{room}/delayed_event/{EVENT_TYPE}/{txn_id}");

	client
		.request(Method::PUT, &client.client_url(UNSTABLE, &path), body)
		.await
}

/// An event a peer marks with the released name alone is sticky here.
///
/// The section carries it under both names, and a later joiner fetches it
/// although the room's joined history visibility hides its other events.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn released_name_alone_is_sticky(
	services: &Services,
	base: &str,
	alice: &Client<'_>,
	room: &RoomId,
) -> Result {
	let ivy_id = register(services, "ivy", IVY).await?;

	register(services, "jude", JUDE).await?;

	let ivy = Client { services, base, token: IVY };
	let jude = Client { services, base, token: JUDE };

	ivy.act(room, "join").await?;

	let event_id = push_released(services, base, &ivy_id, room).await?;

	alice
		.send_text(room, "after-released", "text")
		.await?;

	both_sections_offer(alice, room, &event_id).await?;

	jude.act(room, "join").await?;

	let fetched = jude
		.get(&format!("rooms/{room}/event/{event_id}"))
		.await?;

	require(named_twice(&fetched), "a later joiner's copy lacks one of the names")
}

#[tracing::instrument(level = "debug", skip_all)]
async fn push_released(
	services: &Services,
	base: &str,
	sender: &UserId,
	room: &RoomId,
) -> Result<OwnedEventId> {
	let (_, mut json) = sign(services, sender, room, sticky_text("released")?).await?;

	for key in [STICKY_KEY, "hashes", "signatures", "unsigned"] {
		json.remove(key);
	}

	let sticky = from_value(json!({ "duration_ms": DURATION_MS }))?;

	json.insert(RELEASED_KEY.into(), sticky);

	let version = services.state.get_room_version(room).await?;
	let event_id = services
		.server_keys
		.gen_id_hash_and_sign_event(&mut json, &version)?;

	let pdu = services
		.federation
		.format_pdu_into(json, Some(&version))
		.await;

	deliver(services, base, &event_id, pdu).await?;

	let stored = services.timeline.get_pdu_json(&event_id).await?;

	require(
		stored.contains_key(RELEASED_KEY) && !stored.contains_key(STICKY_KEY),
		"a received event was not stored as it came",
	)?;

	Ok(event_id)
}

/// The sync section goes out under both of its names, with equal content.
///
/// Clients read one name or the other, so a difference would hide the event from
/// some of them.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn both_sections_offer(
	client: &Client<'_>,
	room: &RoomId,
	event_id: &EventId,
) -> Result {
	let sync = client
		.get(&format!("sync?timeout=0&filter={ONE_EVENT}"))
		.await?;

	let joined = joined_room(&sync, room)?;
	let section = &joined[RELEASED_KEY];
	let event = find(&section["events"], event_id)
		.ok_or_else(|| err!("the section omitted the sticky event {event_id}"))?;

	require(named_twice(event), "the section's copy lacks one of the names")?;
	require(section == &joined[STICKY_KEY], "the two sections differ")
}

/// Whether a copy carries its duration and its remaining time under both names.
///
/// The test reads each copy moments after sending, so the remaining time is
/// positive and no longer than the duration.
pub(super) fn named_twice(event: &Value) -> bool {
	let unsigned = &event["unsigned"];
	let remaining = &unsigned[REMAINING];

	has_both_durations(event)
		&& *remaining == unsigned[TTL]
		&& remaining
			.as_u64()
			.is_some_and(|remaining| remaining > 0 && remaining <= DURATION_MS)
}

fn has_both_durations(event: &Value) -> bool {
	let sticky = json!({ "duration_ms": DURATION_MS });

	event[RELEASED_KEY] == sticky && event[STICKY_KEY] == sticky
}

/// An event made here is signed with both names, whichever one asked for it.
///
/// A peer that reads one name alone must still find the event sticky.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn signed_with_both_names(services: &Services, event_id: &EventId) -> Result {
	let stored = services.timeline.get_pdu_json(event_id).await?;

	require(
		has_both_durations(&to_value(stored)?),
		"an event made here was not signed with both names",
	)
}
