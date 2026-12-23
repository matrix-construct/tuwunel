//! MSC1659 with MSC4284: a redaction of a message that lands while the room's
//! policy server signs it.
//!
//! The policy server learns the message's ID before the message is stored, so
//! the redaction waits as a pending row until the send places its target.

use std::{pin::pin, slice::from_ref};

use futures::TryStreamExt;
use serde_json::json;
use tuwunel_core::{
	Result,
	ruma::{EventId, OwnedEventId, RoomId, events::room::redaction::RoomRedactionEventContent},
	utils::future::within,
};
use tuwunel_database::{Ignore, Interfix};
use tuwunel_matrix::pdu::PduBuilder;

use super::{Harness, LOCKED, MESSAGE, parked, send, sent_event, text, wait::WAIT};

/// A message redacted while it is signed is stored redacted.
///
/// The send answers with the ID the redaction names, and both readers get the
/// redacted message, whose transaction only its sender sees. Bob is notified of
/// the next message and not of the redacted one.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn a_redaction_during_the_window_applies(
	h: &Harness<'_>,
	room_id: &RoomId,
) -> Result {
	let content = text("redacted early");
	let sent = h.park_and_send(&h.alice, room_id, MESSAGE, "t21", &content);
	let sent = pin!(sent);
	let sent = parked(h.policy, sent).await?;
	let target = h.event_id(&h.asked(room_id, &h.alice_id).remove(0))?;
	let redaction = RoomRedactionEventContent::new_v11(target.clone());
	let redaction = PduBuilder {
		redacts: Some(target.clone()),
		..PduBuilder::timeline(&redaction)
	};

	let redaction = within(WAIT, h.append(room_id, &h.alice_id, redaction), LOCKED).await;
	let waiting = pending(h, room_id, &target).await;

	h.policy.release.notify_one();

	let answered = sent_event(sent.await?)?;
	let redaction = redaction??;

	assert_eq!(waiting?, from_ref(&redaction), "the redaction did not wait for its target");
	assert_eq!(answered, target, "the message was built again");
	assert_eq!(h.timeline_row_count(room_id, &target).await, 1);

	let alice = h.alice.event(room_id, &target).await?;
	let bob = h.bob.event(room_id, &target).await?;

	for event in [&alice, &bob] {
		let redaction_id = &event["unsigned"]["redacted_because"]["event_id"];

		assert_eq!(event["content"], json!({}), "the message kept its content: {event}");
		assert_eq!(redaction_id, redaction.as_str(), "{event}");
	}

	assert_eq!(alice["unsigned"]["transaction_id"], "t21", "{alice}");
	assert!(bob["unsigned"].get("transaction_id").is_none(), "{bob}");
	assert!(
		pending(h, room_id, &target).await?.is_empty(),
		"the applied redaction still waits"
	);

	let unread = async || {
		h.services
			.pusher
			.notification_count(&h.bob_id, room_id)
			.await
	};

	assert_eq!(unread().await, 0, "the redacted message notified Bob");

	sent_event(send(&h.alice, room_id, MESSAGE, "t21b", &text("next")).await?)?;

	assert_eq!(unread().await, 1, "the next message did not notify Bob");

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn pending(
	h: &Harness<'_>,
	room_id: &RoomId,
	target: &EventId,
) -> Result<Vec<OwnedEventId>> {
	h.services.db["pendingredactions"]
		.keys_prefix(&(room_id, target, Interfix))
		.map_ok(|(_, _, redaction): (Ignore, Ignore, &EventId)| redaction.to_owned())
		.try_collect()
		.await
}
