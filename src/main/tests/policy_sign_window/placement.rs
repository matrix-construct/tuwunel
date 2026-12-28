//! A local send and a relay or backfill of its event store the event once.
//!
//! A send claims its event between its check and its append, so a copy relayed
//! meanwhile writes no outlier row and backfill skips the event. When backfill
//! stores the event first, a send or a remote invite fails with a conflict and
//! leaves the backfilled row in place.

use std::{pin::pin, slice::from_ref};

use axum::http::StatusCode;
use futures::FutureExt;
use serde_json::{Value, from_str, json, value::to_raw_value};
use tuwunel_core::{
	Err, Error, Result, err, implement,
	result::NotFound,
	ruma::{
		CanonicalJsonObject, RoomId, UserId,
		events::room::member::{MembershipState, RoomMemberEventContent},
	},
};
use tuwunel_matrix::{
	event::Event,
	pdu::{PduBuilder, RawPduId},
};
use tuwunel_service::{
	membership::RemoteInvite,
	rooms::timeline::{Backfilled, Local},
};

use super::{Harness, MESSAGE, message, parked, send, sent_event, text, waiting};

/// A copy relayed while the send appends its message waits for the send.
///
/// The send claims the event before it appends, so the copy waits on the claim
/// before its outlier write, then finds the message accepted and writes
/// nothing. The message keeps the state the send stored it on.
pub(super) async fn a_relayed_copy_waits_for_the_append(
	h: &Harness<'_>,
	room_id: &RoomId,
) -> Result {
	let state = h
		.services
		.state
		.get_room_shortstatehash(room_id)
		.await?;

	let members = h.members(room_id).await;
	let content = text("claimed");
	let sent = h.park_and_send(&h.alice, room_id, MESSAGE, "t13", &content);
	let sent = pin!(sent);
	let sent = parked(h.policy, sent).await?;
	let relayed = h.asked(room_id, &h.alice_id).remove(0);
	let event_id = h.event_id(&relayed)?;
	let insert = h
		.services
		.timeline
		.mutex_insert
		.lock(room_id)
		.await;

	h.policy.release.notify_one();

	let sent = waiting(sent)
		.await
		.ok_or_else(|| err!("the send did not wait to insert"))?;

	let claimed = h
		.services
		.timeline
		.mutex_event
		.contains(&event_id);

	let relay = h.relay(&relayed);
	let relay = pin!(relay);
	let relay = waiting(relay).await;
	let outlier_meanwhile = h.outlier(&event_id).await?;

	drop(insert);

	let answered = sent_event(sent.await?)?;
	let relay = relay.ok_or_else(|| err!("the copy did not wait for the send"))?;
	let (status, body) = relay.await?;
	let results: Value = from_str(&body)?;
	let rows = h.timeline_row_count(room_id, &event_id).await;
	let state_before = h
		.services
		.state
		.pdu_shortstatehash(&event_id)
		.await?;

	assert!(claimed, "the send did not claim the message before it appended");
	assert!(!outlier_meanwhile, "the copy wrote an outlier row while the send appended");
	assert_eq!(status, 200, "the transaction was refused: {body}");
	assert_eq!(results["pdus"][event_id.as_str()], json!({}), "the copy was refused: {body}");
	assert_eq!(answered, event_id);
	assert_eq!(rows, 1, "the message has more than one timeline row");
	assert!(!h.outlier(&event_id).await?, "the copy left an outlier row");
	assert_eq!(state_before, state, "the message's state before is not its sender's");
	assert_eq!(h.extremities(room_id).await, from_ref(&event_id));
	assert_eq!(h.members(room_id).await, members);

	Ok(())
}

/// A sender is refused a redaction that backfill stored while it was signed.
///
/// This server does not hold the event the redaction names, so backfill needs no
/// room state and stores the copy while the redaction's sender holds the room.
/// The send then finds the event in the room's history and fails before it
/// writes anything.
pub(super) async fn a_send_backfilled_first_is_refused(
	h: &Harness<'_>,
	room_id: &RoomId,
) -> Result {
	let redaction = json!({ "redacts": "$unheld:remote.example" });
	let state = h
		.services
		.state
		.get_room_shortstatehash(room_id)
		.await?;

	let leaves = h.extremities(room_id).await;
	let sent = h.park_and_send(&h.alice, room_id, "m.room.redaction", "t14b", &redaction);
	let sent = pin!(sent);
	let sent = parked(h.policy, sent).await?;
	let backfilled = async {
		let relayed = h
			.asked(room_id, &h.alice_id)
			.pop()
			.ok_or_else(|| err!("the policy server was not asked about the redaction"))?;

		let event_id = h.event_id(&relayed)?;
		let backfilled = h.backfill(room_id, &relayed).await?;

		Ok::<_, Error>((event_id, backfilled))
	}
	.await;

	// The send ends before a failure above returns.
	h.policy.release.notify_one();

	let (status, body) = sent.await?;
	let (event_id, backfilled) = backfilled?;
	let placed = h.services.timeline.get_pdu_id(&event_id).await?;
	let state_before = h
		.services
		.state
		.pdu_shortstatehash(&event_id)
		.await
		.present()?;

	let state_after = h
		.services
		.state
		.get_room_shortstatehash(room_id)
		.await?;

	assert_eq!(backfilled, Backfilled::Prepended, "backfill turned the copy away");
	assert_eq!(status, StatusCode::CONFLICT, "the redaction was not refused: {body}");
	assert!(matches!(placed, RawPduId::Backfilled(_)), "the backfilled row was replaced");
	assert_eq!(h.extremities(room_id).await, leaves);
	assert_eq!(state_after, state, "the refused send changed the room's state");
	assert_eq!(state_before, None, "the refused send stored the redaction's state before");

	Ok(())
}

/// Backfill of a redaction whose event this server holds waits for its sender,
/// then skips it.
///
/// Placing the copy would rewrite the event under the room's state lock, which
/// the sender holds while the policy server signs the redaction.
pub(super) async fn backfill_waits_for_a_redaction_being_signed(
	h: &Harness<'_>,
	room_id: &RoomId,
) -> Result {
	let target = send(&h.alice, room_id, MESSAGE, "t20", &text("gone")).await?;
	let target_id = sent_event(target)?;
	let redaction = json!({ "redacts": target_id });
	let sent = h.park_and_send(&h.alice, room_id, "m.room.redaction", "t20b", &redaction);
	let sent = pin!(sent);
	let sent = parked(h.policy, sent).await?;
	let Some(relayed) = h.asked(room_id, &h.alice_id).pop() else {
		h.policy.release.notify_one();
		sent.await?;

		return Err!("the policy server was not asked about the redaction");
	};

	let backfill = h.backfill(room_id, &relayed);
	let backfill = pin!(backfill);
	let backfill = waiting(backfill).await;

	h.policy.release.notify_one();

	let answered = sent_event(sent.await?)?;
	let backfill = backfill.ok_or_else(|| err!("backfill did not wait for the send"))?;
	let backfilled = backfill.await?;
	let event_id = h.event_id(&relayed)?;
	let placed = h.services.timeline.get_pdu_id(&event_id).await?;
	let target = h.services.timeline.get_pdu(&target_id).await?;

	assert_eq!(answered, event_id);
	assert_eq!(backfilled, Backfilled::Skipped, "backfill stored the redaction again");
	assert!(matches!(placed, RawPduId::Normal(_)), "backfill replaced the send's row");
	assert!(target.is_redacted(), "the redaction applies");

	Ok(())
}

/// Backfill of a message its sender is appending waits, then skips it.
///
/// The send holds its claim on the message until it is stored, so backfill
/// finds it accepted and leaves its one timeline row as the send stored it.
pub(super) async fn backfill_skips_an_event_being_appended(
	h: &Harness<'_>,
	room_id: &RoomId,
) -> Result {
	let content = text("appended");
	let sent = h.park_and_send(&h.alice, room_id, MESSAGE, "t15", &content);
	let sent = pin!(sent);
	let sent = parked(h.policy, sent).await?;
	let relayed = h.asked(room_id, &h.alice_id).remove(0);
	let event_id = h.event_id(&relayed)?;
	let insert = h
		.services
		.timeline
		.mutex_insert
		.lock(room_id)
		.await;

	h.policy.release.notify_one();

	let sent = waiting(sent)
		.await
		.ok_or_else(|| err!("the send did not wait to insert"))?;

	let backfill = h.backfill(room_id, &relayed);
	let backfill = pin!(backfill);
	let backfill = waiting(backfill).await;

	drop(insert);

	let answered = sent_event(sent.await?)?;
	let backfill = backfill.ok_or_else(|| err!("backfill did not wait for the send"))?;
	let backfilled = backfill.await?;
	let placed = h.services.timeline.get_pdu_id(&event_id).await?;
	let rows = h.timeline_row_count(room_id, &event_id).await;

	assert_eq!(answered, event_id);
	assert_eq!(backfilled, Backfilled::Skipped, "backfill stored the message again");
	assert!(matches!(placed, RawPduId::Normal(_)), "backfill replaced the send's row");
	assert_eq!(rows, 1, "the message has more than one timeline row");

	Ok(())
}

/// A sender is refused a message that backfill stored while it was signed.
///
/// The message's sender left the room unlocked while it was signed, and finds
/// the event in the room's history once it holds the room again.
pub(super) async fn a_message_backfilled_meanwhile_is_refused(
	h: &Harness<'_>,
	room_id: &RoomId,
) -> Result {
	let leaves = h.extremities(room_id).await;
	let content = text("history");
	let sent = h.park_and_send(&h.alice, room_id, MESSAGE, "t16", &content);
	let sent = pin!(sent);
	let sent = parked(h.policy, sent).await?;
	let relayed = h.asked(room_id, &h.alice_id).remove(0);
	let event_id = h.event_id(&relayed)?;
	let backfilled = h.backfill(room_id, &relayed).await?;

	h.policy.release.notify_one();

	let (status, body) = sent.await?;
	let placed = h.services.timeline.get_pdu_id(&event_id).await?;

	assert_eq!(backfilled, Backfilled::Prepended, "backfill turned the copy away");
	assert_eq!(status, StatusCode::CONFLICT, "the message was not refused: {body}");
	assert!(matches!(placed, RawPduId::Backfilled(_)), "the backfilled row was replaced");
	assert_eq!(h.extremities(room_id).await, leaves);

	Ok(())
}

/// A send whose event backfill stored first reports that it stored nothing.
///
/// A delayed event's sender reads an inner error as an event stored with a
/// failed effect, so a backfilled copy, which the send never appended, fails
/// the send outright.
pub(super) async fn a_send_backfilled_first_was_not_stored(
	h: &Harness<'_>,
	room_id: &RoomId,
) -> Result {
	let leaves = h.extremities(room_id).await;
	let state_lock = h.services.state.mutex.lock(room_id).await;

	h.policy.park(room_id);

	let local = Local {
		sender: &h.alice_id,
		room_id,
		client_txn: None,
		state_lock: &state_lock,
		ask_antispam: false,
	};

	let stored = h
		.services
		.timeline
		.build_and_store_pdu(message("delayed"), local);

	let stored = pin!(stored);
	let stored = parked(h.policy, stored).await?;
	let relayed = h.asked(room_id, &h.alice_id).remove(0);
	let event_id = h.event_id(&relayed)?;
	let backfilled = h.backfill(room_id, &relayed).await?;

	h.policy.release.notify_one();

	let stored = stored.await;
	let refused = matches!(stored, Err(Error::Conflict(_)));
	let placed = h.services.timeline.get_pdu_id(&event_id).await?;

	assert_eq!(backfilled, Backfilled::Prepended, "backfill turned the copy away");
	assert!(refused, "the send was reported stored: {stored:?}");
	assert!(matches!(placed, RawPduId::Backfilled(_)), "the backfilled row was replaced");
	assert_eq!(h.extremities(room_id).await, leaves);

	Ok(())
}

/// A remote invite that backfill stored first is refused.
///
/// The invite's sender leaves the room unlocked once the invite is built, and
/// the policy server signs it before the invitee's server sees it, so backfill
/// can store the copy meanwhile. The countersigned invite then finds the event
/// in the room's history and fails with a conflict, so it is not reported sent.
pub(super) async fn an_invite_backfilled_first_is_refused(
	h: &Harness<'_>,
	room_id: &RoomId,
) -> Result {
	let leaves = h.extremities(room_id).await;
	let invitee = UserId::parse(format!("@invitee:{}", h.policy.name))?;
	let content = RoomMemberEventContent::new(MembershipState::Invite);
	let state_lock = h.services.state.mutex.lock(room_id).await;

	h.policy.park(room_id);

	let federated = h
		.services
		.membership
		.federate_invite(RemoteInvite {
			sender: &h.alice_id,
			invitee: &invitee,
			room_id,
			invite: PduBuilder::state(invitee.as_str(), &content),
			state_lock,
			answer_within: None,
		});

	let federated = pin!(federated);
	let federated = parked(h.policy, federated).await?;
	let relayed = h.asked(room_id, &h.alice_id).remove(0);
	let event_id = h.event_id(&relayed)?;
	let backfilled = h.backfill(room_id, &relayed).await?;

	h.policy.release.notify_one();

	let federated = federated.await;
	let refused = matches!(federated, Err(Error::Conflict(_)));
	let placed = h.services.timeline.get_pdu_id(&event_id).await?;
	let invited = h
		.services
		.state_cache
		.is_invited(&invitee, room_id)
		.await;

	assert_eq!(backfilled, Backfilled::Prepended, "backfill turned the copy away");
	assert!(refused, "the invite was reported stored: {federated:?}");
	assert!(matches!(placed, RawPduId::Backfilled(_)), "the backfilled row was replaced");
	assert!(!invited, "the refused invite was recorded");
	assert_eq!(h.extremities(room_id).await, leaves);

	Ok(())
}

#[implement(Harness, params = "<'_>")]
async fn backfill(&self, room_id: &RoomId, event: &CanonicalJsonObject) -> Result<Backfilled> {
	let pdu = to_raw_value(event)?;

	self.services
		.timeline
		.backfill_pdu(room_id, &self.policy.name, pdu)
		.boxed() // size firewall
		.await
}
