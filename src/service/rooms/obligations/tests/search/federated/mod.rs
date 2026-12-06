//! A federated message's search record outlives a crash after the message's
//! write, and its run's commit decides what a later crash leaves.
//!
//! Phase 0 ends the process once the message's write is durable. Phase 1
//! finds the record outstanding with nothing indexed, then runs the worker to
//! a crash on one side of the record's commit, which phase 2 reads back. The
//! room's events leave appservice records too, which wait for the appservice
//! registry's boot load; no phase runs it, so the search record's run is the
//! only one to reach a commit.

use futures::TryFutureExt;
use ruma::{
	EventId, OwnedEventId, RoomId, RoomVersionId, ServerName, UserId, room_id, server_name,
	user_id,
};
use serde_json::{Value as JsonValue, json};
use tuwunel_core::{Result, config::Figment};
use tuwunel_database::{SEP, keyval::KeyBuf};
use tuwunel_matrix::pdu::RawPduId;

use super::{Exit, crash_at, indexed, outstanding_of, ran, tag, tokens, with_worker};
use crate::{
	Services,
	test_utils::{
		Crash, crash_at_write, creator_join, phased_fixture, receive, remote_create, remote_key,
		remote_signed, timeline_room,
	},
};

type SignedEvent = (OwnedEventId, JsonValue);

#[tokio::test]
async fn a_federated_messages_record_outlives_a_crash_before_its_run_commits() -> Result {
	crashed_running(false).await
}

#[tokio::test]
async fn a_federated_messages_run_commits_its_words_before_a_crash() -> Result {
	crashed_running(true).await
}

async fn crashed_running(committed: bool) -> Result {
	let Some((phase, fixture)) = phased_fixture(3, |_| Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	match phase {
		| 0 => crash_after_receiving(services).await,
		| 1 => run_to_crash(services, committed).await,
		| _ => run_crashed(services, committed).await,
	}
}

/// Lays the room down and receives the message, ending the process once its
/// write is durable.
///
/// The exit is armed on the message's timeline row and reference, the room's
/// leaves by its prefix, and the room's search lane, whose key the message's
/// count completes.
async fn crash_after_receiving(services: &Services) -> Result {
	let [create, join, message] = template(services)?;
	let in_room =
		|id: &EventId| KeyBuf::from_slice(&[room().as_bytes(), &[SEP], id.as_bytes()].concat());

	timeline_room(services, room(), [create, join.clone()]).await?;

	let shortroomid = services.short.get_shortroomid(room()).await?;
	let lane = KeyBuf::from_slice(&[&shortroomid.to_be_bytes()[..], &[tag::SEARCH]].concat());
	let rows = [
		("eventid_pduid", KeyBuf::from_slice(message.0.as_bytes())),
		("roomid_pduleaves", KeyBuf::from_slice(&[room().as_bytes(), &[SEP]].concat())),
		("referencedevents", in_room(&join.0)),
		("roomeffectpdu_obligation", lane),
	];

	let received = receive(services, remote(), room(), message).map_ok(drop);

	crash_at_write(services, &rows, Crash::After, received).await
}

async fn run_to_crash(services: &Services, committed: bool) -> Result {
	let id = message_id(services).await?;
	let exit = match committed {
		| true => Exit::After(1),
		| false => Exit::Before,
	};

	assert_eq!(outstanding_of(services, tag::SEARCH).await?, [id], "the record outlives it");
	assert!(tokens(services).await?.is_empty(), "with nothing indexed");

	crash_at(services, exit).await
}

async fn run_crashed(services: &Services, committed: bool) -> Result {
	let id = message_id(services).await?;
	let records = outstanding_of(services, tag::SEARCH).await?;
	let index = tokens(services).await?;

	match committed {
		| true => {
			assert!(records.is_empty(), "the committed run deleted the record");
			assert_eq!(index, indexed(id), "and indexed the words");
		},
		| false => {
			assert_eq!(records, [id], "the record outlives the uncommitted run");
			assert!(index.is_empty(), "with nothing indexed");
		},
	}

	if committed {
		return Ok(());
	}

	let runs = with_worker(services, ran(services, 1)).await;

	assert_eq!(runs, [id], "the restart runs the kept record");
	assert_eq!(tokens(services).await?, indexed(id), "and indexes the words");

	Ok(())
}

async fn message_id(services: &Services) -> Result<RawPduId> {
	let [.., (message, _)] = template(services)?;

	services.timeline.get_pdu_id(&message).await
}

/// Returns the signed create, creator join and message events in timeline
/// order.
fn template(services: &Services) -> Result<[SignedEvent; 3]> {
	let key = remote_key(services, remote())?;
	let sign = |event| remote_signed(remote(), &key, &RoomVersionId::V11, event);
	let create = sign(remote_create(room(), creator()))?;
	let join = sign(creator_join(room(), creator().as_str(), &create.0))?;
	let message = sign(json!({
		"type": "m.room.message",
		"content": { "msgtype": "m.text", "body": "Searchable words" },
		"room_id": room(),
		"sender": creator(),
		"origin_server_ts": 3,
		"depth": 3,
		"prev_events": [join.0],
		"auth_events": [create.0, join.0],
	}))?;

	Ok([create, join, message])
}

fn room() -> &'static RoomId { room_id!("!searched:remote.example") }

fn remote() -> &'static ServerName { server_name!("remote.example") }

fn creator() -> &'static UserId { user_id!("@creator:remote.example") }
