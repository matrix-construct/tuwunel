#![cfg(test)]

use futures::{TryStreamExt, stream::try_unfold};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json, value::RawValue as RawJsonValue};
use tokio::{
	net::TcpListener,
	spawn,
	sync::mpsc::{UnboundedReceiver, unbounded_channel},
};
use tuwunel_core::{
	Result, implement,
	ruma::{
		EventId, MilliSecondsSinceUnixEpoch, OwnedEventId, OwnedServerName, RoomId,
		TransactionId, UserId,
		api::federation::transactions::send_transaction_message::v1::Request as TransactionRequest,
		events::{
			relation::Thread,
			room::message::{
				Relation, RoomMessageEventContent, RoomMessageEventContentWithoutRelation,
			},
		},
	},
};
use tuwunel_matrix::pdu::PduBuilder;
use tuwunel_service::Services;

use self::{
	client::{Client, register},
	federation::send,
	fixture::boot,
	latest::latest,
	obligations::drained,
	sign::sign,
	stub::{Stub, parse, recv_txn, register as register_stub, serve},
};

mod client;
mod fixture;

#[path = "client/event.rs"]
mod event;

#[expect(dead_code)] // Only the request signed by the server itself is sent.
mod federation;

#[path = "fixture/latest.rs"]
mod latest;

#[expect(dead_code)] // Only the self-membership action is used from the add-on.
#[path = "client/membership.rs"]
mod membership;

#[path = "fixture/obligations.rs"]
mod obligations;

#[path = "client/put.rs"]
mod put;

#[path = "fixture/sign.rs"]
mod sign;

#[path = "appservice/stub.rs"]
mod stub;

const AUTHOR_TOKEN: &str = "appservice-delivery-author-token-0";
const BRIDGED_TOKEN: &str = "appservice-delivery-bridged-token-0";

/// The stub appservice registers under this id.
///
/// Its users namespace holds the bridged user, which bridges the room by
/// membership.
const BRIDGE: &str = "delivery";

/// No room holds this thread root.
///
/// A reply to it is stored, then fails its thread effect.
const UNKNOWN_ROOT: &str = "$unknown:localhost";

/// A reply to [`UNKNOWN_ROOT`] fails with this message.
///
/// A local send answers it, and a pushed reply's per-PDU result carries it.
const THREAD_ERROR: &str =
	"M_INVALID_PARAM: Invalid event_id in thread message: M_NOT_FOUND: Not found in database";

type Transactions = UnboundedReceiver<(String, Vec<u8>)>;

struct Bridged<'a> {
	services: &'a Services,
	base: &'a str,
	author: Client<'a>,
	author_id: &'a UserId,
	room_id: &'a RoomId,
}

/// Events reach an appservice through their obligations records.
///
/// A local message and an event a peer pushes each reach the appservice
/// bridged into their room, and so does a threaded reply to a root the server
/// lacks, whose thread effect fails after the event is stored. A retried local
/// send of such a reply answers the stored event and delivers it once.
#[test]
fn stored_events_reach_their_appservice() -> Result {
	boot("appservice-delivery", ["logging.enable=false"], exercise)
}

async fn exercise(services: &Services, base: &str) -> Result {
	let author_id = register(services, "author", AUTHOR_TOKEN).await?;

	register(services, "_delivery_bridged", BRIDGED_TOKEN).await?;

	let listener = TcpListener::bind("127.0.0.1:0").await?;
	let url = format!("http://{}", listener.local_addr()?);
	let (sender, mut transactions) = unbounded_channel();
	let stub = spawn(serve(listener, sender));
	let bridge = Stub {
		id: BRIDGE,
		url: &url,
		sender_localpart: "_delivery_bot",
		users: "@_delivery_.*",
		msc3202: false,
	};

	register_stub(services, &bridge).await?;

	let author = Client { services, base, token: AUTHOR_TOKEN };
	let bridged = Client { services, base, token: BRIDGED_TOKEN };
	let room_id = author
		.create_room(&json!({ "preset": "public_chat" }))
		.await?;

	bridged.act(&room_id, "join").await?;

	let room = Bridged {
		services,
		base,
		author,
		author_id: &author_id,
		room_id: &room_id,
	};

	let outcome = room.cases(&mut transactions).await;

	stub.abort();

	outcome
}

#[implement(Bridged, params = "<'_>")]
async fn cases(&self, transactions: &mut Transactions) -> Result {
	self.local_message(transactions).await?;
	self.pushed_message(transactions).await?;
	self.pushed_orphan(transactions).await?;
	self.retried_orphan(transactions).await?;

	drained(self.services).await;

	Ok(())
}

#[implement(Bridged, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn local_message(&self, transactions: &mut Transactions) -> Result {
	let event_id = self
		.author
		.send_text(self.room_id, "local", "local delivery")
		.await?;

	delivered(transactions, &event_id).await?;

	Ok(())
}

#[implement(Bridged, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn pushed_message(&self, transactions: &mut Transactions) -> Result {
	let content = RoomMessageEventContent::text_plain("pushed delivery");
	let (event_id, pdu) = self.signed(&content).await?;
	let results = self.push(pdu).await?;

	assert_eq!(results[event_id.as_str()], json!({}), "unexpected result: {results}");

	delivered(transactions, &event_id).await?;

	Ok(())
}

/// Pushes a reply to a thread root the server lacks.
///
/// The event is stored though its thread effect fails, the per-PDU result
/// carries that failure, and the event still reaches the appservice.
#[implement(Bridged, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn pushed_orphan(&self, transactions: &mut Transactions) -> Result {
	let thread = Thread::without_fallback(OwnedEventId::try_from(UNKNOWN_ROOT)?);
	let content = RoomMessageEventContentWithoutRelation::text_plain("pushed orphan")
		.with_relation(Some(Relation::Thread(thread)));

	let (event_id, pdu) = self.signed(&content).await?;
	let results = self.push(pdu).await?;

	assert_eq!(
		results[event_id.as_str()]["error"],
		THREAD_ERROR,
		"unexpected result: {results}"
	);

	assert_eq!(latest(self.services, self.room_id).await?, event_id, "it was not stored");

	delivered(transactions, &event_id).await?;

	Ok(())
}

/// Sends a local reply to a thread root the server lacks, then retries it.
///
/// The first send returns the thread error and the retry the stored event's
/// ID, and the appservice receives the event once.
#[implement(Bridged, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn retried_orphan(&self, transactions: &mut Transactions) -> Result {
	let orphan = json!({
		"msgtype": "m.text",
		"body": "local orphan",
		"m.relates_to": {"rel_type": "m.thread", "event_id": UNKNOWN_ROOT},
	});

	let path = format!("rooms/{}/send/m.room.message/orphan", self.room_id);
	let response = self
		.author
		.request(Method::PUT, &self.author.url(&path), &orphan)
		.await?;

	let status = response.status();
	let error: Value = response.json().await?;
	let stored = latest(self.services, self.room_id).await?;

	assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
	assert_eq!(error["errcode"], "M_INVALID_PARAM", "not the thread error: {error}");
	assert_eq!(error["error"], THREAD_ERROR, "not the thread error: {error}");

	let retry = self.author.put_event(&path, &orphan).await?;

	assert_eq!(retry, stored, "the retry answered another event");

	// With no record failing, an appservice's events go out in room order, so
	// the later message arrives after any copy of the reply.
	let after = self
		.author
		.send_text(self.room_id, "after", "after the orphan")
		.await?;

	let events = delivered(transactions, &after).await?;
	let copies: Vec<_> = events
		.iter()
		.filter(|event| event["content"]["body"] == "local orphan")
		.filter_map(|event| event["event_id"].as_str())
		.collect();

	assert_eq!(copies, [stored.as_str()], "the reply did not arrive once");

	Ok(())
}

/// Builds a message from the author, signed as the server.
///
/// It comes back with its ID, in the form a peer pushes it, and is not
/// appended.
#[implement(Bridged, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn signed(
	&self,
	content: &RoomMessageEventContent,
) -> Result<(OwnedEventId, Box<RawJsonValue>)> {
	let builder = PduBuilder::timeline(content);
	let (event, json) = sign(self.services, self.author_id, self.room_id, builder).await?;
	let pdu = self
		.services
		.federation
		.format_pdu_into(json, None)
		.await;

	Ok((event.event_id, pdu))
}

/// Pushes one PDU through `/send`, the server its own origin.
///
/// The per-PDU results come back; a refused transaction fails the test.
#[implement(Bridged, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn push(&self, pdu: Box<RawJsonValue>) -> Result<Value> {
	let origin = self.services.globals.server_name().to_owned();
	let (status, body) = send(self.services, self.base, transaction(origin, pdu)).await?;

	assert_eq!(status, 200, "the transaction was refused: {body}");

	let response: Value = serde_json::from_str(&body)?;

	Ok(response["pdus"].clone())
}

/// Receives the stub's transactions until one carries `event_id`, returning
/// every event they carried.
///
/// A transaction not arriving within the stub's wait fails the test.
#[tracing::instrument(level = "debug", skip_all)]
async fn delivered(transactions: &mut Transactions, event_id: &EventId) -> Result<Vec<Value>> {
	try_unfold((transactions, false), async |(transactions, found)| {
		if found {
			return Ok(None);
		}

		let (_, body) = recv_txn(transactions).await?;
		let events = carried(&parse(&body)?);
		let found = events
			.iter()
			.any(|event| event["event_id"] == event_id.as_str());

		Ok(Some((events, (transactions, found))))
	})
	.try_concat()
	.await
}

fn carried(body: &Value) -> Vec<Value> {
	body["events"]
		.as_array()
		.cloned()
		.unwrap_or_default()
}

fn transaction(origin: OwnedServerName, pdu: Box<RawJsonValue>) -> TransactionRequest {
	let now = MilliSecondsSinceUnixEpoch::now();
	let mut request = TransactionRequest::new(TransactionId::new(), origin, now); // non_exhaustive

	request.pdus = vec![pdu];
	request
}
