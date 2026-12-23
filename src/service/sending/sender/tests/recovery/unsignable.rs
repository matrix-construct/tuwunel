use std::iter::once;

use ruma::{CanonicalJsonObject, room_id};
use serde_json::{Value, from_value, json, to_value, to_vec};
use tuwunel_core::{Err, Error, Result, config::Figment};

use super::{
	super::{delivered, enqueue},
	SendingFutures, TransactionStatus, WakeQueue,
};
use crate::{
	Services,
	sending::{Destination, EduBuf, SendingEvent},
	test_utils::{alice, fixture, invite_only, nested, send, with_field},
};

/// A queued EDU its transaction could not be signed with is acknowledged
/// without a send.
///
/// Canonical JSON has neither fractions nor integers past 2^53 - 1, and an
/// EDU's content may nest 124 containers in a transaction. An EDU within those
/// limits is sent.
#[tokio::test]
async fn unsignable_edus_are_acknowledged_without_a_send() -> Result {
	let Some(fixture) = fixture(unfiltered()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let edu = |content: Value| {
		to_vec(&json!({ "edu_type": "m.test", "content": content }))
			.map(EduBuf::from_vec)
			.map(SendingEvent::Edu)
	};

	let refused = [json!({ "n": 1.5 }), json!({ "n": 9_007_199_254_740_992_u64 }), nested(125)];

	for content in refused {
		let error = attempt(services, 1, edu(content)?).await?;

		assert!(error.is_none(), "an unsignable EDU was sent: {error:?}");
	}

	for (port, content) in [(2, json!({ "n": 9_007_199_254_740_991_u64 })), (3, nested(124))] {
		let error = attempt(services, port, edu(content)?).await?;

		assert_unreachable(error.as_ref());
	}

	Ok(())
}

/// A queued event nested too deeply to sign is acknowledged without a send.
///
/// The event is stored as an older version could have left it. One container
/// less is sent, as is an event whose unsigned data alone nests that deep,
/// since no peer is sent it.
#[tokio::test]
async fn an_unsignable_event_is_acknowledged_without_a_send() -> Result {
	let Some(fixture) = fixture(unfiltered()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!deep:localhost");
	let state_lock = services.state.mutex.lock(room).await;

	invite_only(services, room, alice(), &state_lock).await?;

	let cases = [
		(1, "content", nested(125), false),
		(2, "content", nested(124), true),
		(3, "unsigned", json!({ "prev_content": nested(125) }), true),
	];

	for (port, field, value, sends) in cases {
		let content = json!({ "msgtype": "m.text", "body": "shallow" });
		let event_id = send(services, room, alice(), content, &state_lock).await?;
		let pdu_id = services.timeline.get_pdu_id(&event_id).await?;
		let stored = services.timeline.get_pdu_json(&event_id).await?;
		let deep = with_field(to_value(stored)?, field, value);
		let deep: CanonicalJsonObject = from_value(deep)?;

		services
			.timeline
			.replace_pdu(&pdu_id, &deep)
			.await?;

		let error = attempt(services, port, SendingEvent::Pdu(pdu_id)).await?;

		if sends {
			assert_unreachable(error.as_ref());
		} else {
			assert!(error.is_none(), "an unsignable event was sent: {error:?}");
		}
	}

	Ok(())
}

fn unfiltered() -> Figment {
	Figment::new().merge(("network.http.ip_range_denylist", Vec::<String>::new()))
}

/// Dispatches one queued event to a loopback port nothing listens on, and
/// returns the error of the send, if one was tried.
///
/// Without one the event's row must be gone once the response is handled.
async fn attempt(services: &Services, port: u16, event: SendingEvent) -> Result<Option<Error>> {
	let sending = &services.sending;
	let dest = Destination::Federation(format!("127.0.0.1:{port}").try_into()?);
	let row = enqueue(sending, &dest, event);
	let key = row.0.clone();
	let active = &sending.db.db["servercurrentevent_data"];

	sending.db.mark_as_active(once(&row));
	active.exists(&key).await?;

	let completion = sending
		.send_events(dest.clone(), vec![row], None)
		.await;

	if let Err((_, error)) = completion.result {
		return Ok(Some(error));
	}

	let mut futures = SendingFutures::new(); // response state out-param
	let mut statuses = [(dest.clone(), TransactionStatus::Running { tries: 0 })].into();
	let mut wakes = WakeQueue::new(); // response state out-param

	sending
		.handle_response(
			delivered(&dest, completion.keys),
			&mut futures,
			&mut statuses,
			&mut wakes,
		)
		.await;

	match active.exists(&key).await {
		| Err(error) if error.is_missing() => Ok(None),
		| Err(error) => Err(error),
		| Ok(()) => Err!("the acknowledged row is still active"),
	}
}

fn assert_unreachable(error: Option<&Error>) {
	assert!(
		matches!(error, Some(Error::Reqwest(_))),
		"the send did not reach the connection: {error:?}"
	);
}
