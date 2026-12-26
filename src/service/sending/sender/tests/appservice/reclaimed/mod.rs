use std::pin::pin;

use futures::{
	FutureExt,
	future::{Either, select, try_join},
};
use ruma::api::appservice::{Namespaces, Registration};
use serde_json::{json, to_vec};
use tokio::net::TcpListener;
use tuwunel_core::{Result, config::Figment};

use super::super::enqueue;
use crate::{
	sending::{Destination, EduBuf, SendingEvent},
	test_utils::{
		alice, appservice_registration, bob, exchange, listen, loaded_fixture, namespace,
	},
};

/// A queued private receipt is held to the registration that is sent it.
///
/// An appservice keeps its queue when its registration changes under the same
/// ID. Once it no longer claims the reader, the private receipt is dropped, and
/// a transaction with nothing else in it is not sent. A public one still goes out.
#[tokio::test]
async fn a_private_receipt_is_dropped_with_the_claim_on_its_reader() -> Result {
	let Some(fixture) = loaded_fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (listener, url) = listen().await?;
	let dest = Destination::Appservice("bridge".into());
	let cases = [
		("m.read.private", alice(), true),
		("m.read.private", bob(), false),
		("m.read", bob(), true),
	];

	for (kind, claimed, delivered) in cases {
		let namespaces = Namespaces {
			users: namespace(claimed.as_str()),
			..Namespaces::new()
		};

		let registration = Registration {
			url: Some(url.clone()),
			receive_ephemeral: true,
			..appservice_registration("bridge", namespaces)
		};

		services
			.appservice
			.register_appservice(registration)
			.await?;

		let receipt = json!({
			"type": "m.receipt",
			"room_id": "!room:localhost",
			"content": { "$event": { kind: { alice(): { "ts": 7 } } } },
		});

		let receipt = EduBuf::from_vec(to_vec(&receipt)?);
		let queued = enqueue(&services.sending, &dest, SendingEvent::Edu(receipt));
		let sending = services
			.sending
			.send_events(dest.clone(), vec![queued], None)
			.map(|response| response.result.map_err(|(_, error)| error));

		if !delivered {
			unsent(sending, &listener, kind).await?;

			continue;
		}

		let (_, request) = try_join(sending, exchange(&listener)).await?;

		assert!(request.contains(&format!("\"{kind}\"")), "{kind}: {request}");
	}

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn unsent<Sending>(sending: Sending, listener: &TcpListener, kind: &str) -> Result
where
	Sending: Future<Output = Result<Destination>> + Send,
{
	match select(pin!(sending), pin!(listener.accept())).await {
		| Either::Left((sent, _)) => sent.map(|_| ()),
		| Either::Right(_) => panic!("{kind} was sent"),
	}
}
