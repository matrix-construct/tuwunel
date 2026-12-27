#![cfg(test)]

use futures::{TryStreamExt, stream::try_unfold};
use reqwest::{Method, StatusCode};
use serde_json::{
	Value, json,
	value::{RawValue as RawJsonValue, to_raw_value},
};
use tokio::{
	net::TcpListener,
	spawn,
	sync::mpsc::{UnboundedReceiver, unbounded_channel},
	task::JoinSet,
};
use tuwunel_core::{
	Result, implement,
	ruma::{
		EventId, MilliSecondsSinceUnixEpoch, OwnedEventId, OwnedServerName, RoomId,
		RoomVersionId, TransactionId, UserId,
		api::federation::{
			membership::create_invite::v2::Request as InviteRequest,
			transactions::send_transaction_message::v1::Request as TransactionRequest,
		},
		events::{
			relation::Thread,
			room::{
				member::{MembershipState, RoomMemberEventContent},
				message::{
					Relation, RoomMessageEventContent, RoomMessageEventContentWithoutRelation,
				},
			},
		},
		serde::Raw,
	},
};
use tuwunel_matrix::pdu::{PduBuilder, SENDER_DEVICE};
use tuwunel_service::Services;

use self::{
	client::{Client, register},
	damaged_root::{DAMAGED_ROOT, THREAD_ERROR, damage_root},
	federation::send,
	fixture::boot,
	latest::latest,
	membership::room_path,
	obligations::drained,
	refused::refused,
	sign_pdu::sign_pdu,
	stub::{Stub, parse, recv_txn, register as register_stub, serve},
};

mod client;
mod fixture;

#[path = "client/answered.rs"]
mod answered;

#[path = "fixture/damaged_root.rs"]
mod damaged_root;

#[path = "client/refused.rs"]
mod refused;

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

#[path = "fixture/sign_pdu.rs"]
mod sign_pdu;

#[path = "appservice/stub.rs"]
mod stub;

const AUTHOR_TOKEN: &str = "appservice-delivery-author-token-0";
const BRIDGED_TOKEN: &str = "appservice-delivery-bridged-token-0";

/// The stub appservice registers under this id.
///
/// Its users namespace holds the bridged user, which bridges the room by
/// membership.
const BRIDGE: &str = "delivery";

const UNKNOWN_ROOT: &str = "$unknown:localhost";

type Transactions = UnboundedReceiver<(String, Vec<u8>)>;

/// One receipt: the event it names, its kind and its reader.
///
/// Its time is checked when it is read and left out, since no test knows it.
type Receipt = (String, String, String);

struct Bridged<'a> {
	services: &'a Services,
	base: &'a str,
	author: Client<'a>,
	author_id: &'a UserId,
	bridged: Client<'a>,
	bridged_id: &'a UserId,
	room_id: &'a RoomId,
}

/// Events reach an appservice through their obligations records.
///
/// A local message and an event a peer pushes each reach the appservice
/// bridged into their room, and so does a threaded reply to a root the server
/// lacks, whose thread effect fails after the event is stored. A retried local
/// send of such a reply answers the stored event and delivers it once. Each
/// invite a peer sends to a room this server is not in arrives in its own
/// appservice transaction. An event keeps the `transaction_id` its client sent
/// it under only when the appservice's own user sent it. A private read receipt
/// goes only to the appservice that claims its reader.
#[test]
fn stored_events_reach_their_appservice() -> Result {
	boot("appservice-delivery", ["logging.enable=false"], exercise)
}

async fn exercise(services: &Services, base: &str) -> Result {
	let author_id = register(services, "author", AUTHOR_TOKEN).await?;

	let bridged_id = register(services, "_delivery_bridged", BRIDGED_TOKEN).await?;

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
		ephemeral: false,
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
		bridged,
		bridged_id: &bridged_id,
		room_id: &room_id,
	};

	let outcome = room.cases(&mut transactions).await;

	stub.abort();

	outcome
}

#[implement(Bridged, params = "<'_>")]
async fn cases(&self, transactions: &mut Transactions) -> Result {
	self.local_message(transactions).await?;
	self.transaction_ids(transactions).await?;
	self.pushed_message(transactions).await?;
	self.unfailing(transactions).await?;
	damage_root(self.services, self.room_id).await?;

	self.pushed_orphan(transactions).await?;
	self.retried_orphan(transactions).await?;
	self.remote_invites(transactions).await?;
	self.private_receipts().await?;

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

/// Sends a message from the appservice's own user, then one from another user.
///
/// Only the first arrives with the `transaction_id` its client sent it under,
/// and neither names the device that sent it.
#[implement(Bridged, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn transaction_ids(&self, transactions: &mut Transactions) -> Result {
	let sends = [(&self.bridged, "own", Some(json!("own"))), (&self.author, "foreign", None)];

	for (sender, txn_id, served) in sends {
		let event_id = sender
			.send_text(self.room_id, txn_id, "transaction ID")
			.await?;

		let events = delivered(transactions, &event_id).await?;
		let unsigned = events
			.iter()
			.find(|event| event["event_id"] == event_id.as_str())
			.map(|event| &event["unsigned"])
			.expect("the delivered event");

		assert_eq!(unsigned.get("transaction_id"), served.as_ref(), "{txn_id}: {unsigned}");
		assert_eq!(unsigned.get(SENDER_DEVICE), None, "{txn_id}: {unsigned}");
	}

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

/// Pushes a reply to a thread root the server lacks and a message whose body is
/// a number.
///
/// Neither fails an effect, so the peer is told that both were accepted, and a
/// local reply to that root is answered with its ID.
#[implement(Bridged, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn unfailing(&self, transactions: &mut Transactions) -> Result {
	let reply = json!({
		"msgtype": "m.text",
		"body": "unknown root",
		"m.relates_to": {"rel_type": "m.thread", "event_id": UNKNOWN_ROOT},
	});

	for content in [reply.clone(), json!({"msgtype": "m.text", "body": 5})] {
		let builder = PduBuilder {
			content: Raw::from_json(to_raw_value(&content)?),
			..PduBuilder::default()
		};

		let (event_id, pdu) =
			sign_pdu(self.services, self.author_id, self.room_id, builder).await?;

		let results = self.push(pdu).await?;

		assert_eq!(results[event_id.as_str()], json!({}), "{content}: {results}");

		delivered(transactions, &event_id).await?;
	}

	let path = format!("rooms/{}/send/m.room.message/unknown", self.room_id);
	let sent = self.author.put_event(&path, &reply).await?;
	let retry = self.author.put_event(&path, &reply).await?;

	assert_eq!(retry, sent, "the retry answered another event");

	let events = delivered(transactions, &sent).await?;
	let copies = events
		.iter()
		.filter(|event| event["event_id"] == sent.as_str())
		.count();

	assert_eq!(copies, 1, "the reply did not arrive once");

	Ok(())
}

/// Pushes a reply to a thread root the server cannot read.
///
/// The event is stored though its thread effect fails, the per-PDU result
/// carries that failure, and the event still reaches the appservice.
#[implement(Bridged, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn pushed_orphan(&self, transactions: &mut Transactions) -> Result {
	let thread = Thread::without_fallback(OwnedEventId::try_from(DAMAGED_ROOT)?);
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

/// Sends a local reply to a thread root the server cannot read, then retries it.
///
/// The first send returns the thread error and the retry the stored event's
/// ID, and the appservice receives the event once.
#[implement(Bridged, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn retried_orphan(&self, transactions: &mut Transactions) -> Result {
	let orphan = json!({
		"msgtype": "m.text",
		"body": "local orphan",
		"m.relates_to": {"rel_type": "m.thread", "event_id": DAMAGED_ROOT},
	});

	let path = format!("rooms/{}/send/m.room.message/orphan", self.room_id);
	let response = self
		.author
		.request(Method::PUT, &self.author.url(&path), &orphan)
		.await?;

	let stored = latest(self.services, self.room_id).await?;

	let error = refused(response, StatusCode::BAD_REQUEST, "M_INVALID_PARAM").await?;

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

/// Receives two invites to rooms the server is not in.
///
/// An appservice discards a transaction whose ID it has seen, so the two
/// invites must arrive under different ones.
#[implement(Bridged, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn remote_invites(&self, transactions: &mut Transactions) -> Result {
	let first = self.remote_invite(transactions).await?;
	let second = self.remote_invite(transactions).await?;

	assert_ne!(first, second, "both invites arrived under one transaction ID");

	Ok(())
}

/// Invites the appservice's user to a room the server left, and returns the ID
/// of the transaction it arrives in.
///
/// The transaction holds the invite alone, under its own event ID. Were the
/// server still in the room, no transaction would come.
#[implement(Bridged, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn remote_invite(&self, transactions: &mut Transactions) -> Result<String> {
	let room_id = self
		.author
		.create_room(&json!({ "room_version": "11" }))
		.await?;

	let content = RoomMemberEventContent::new(MembershipState::Invite);
	let builder = PduBuilder::state(self.bridged_id.to_string(), &content);
	let (event_id, event) = sign_pdu(self.services, self.author_id, &room_id, builder).await?;

	self.author.act(&room_id, "leave").await?;

	let request = InviteRequest {
		room_id,
		event_id: event_id.clone(),
		room_version: RoomVersionId::V11,
		event,
		invite_room_state: Vec::new(),
		via: None,
	};

	let (status, body) = send(self.services, self.base, request).await?;

	assert_eq!(status, 200, "the invite was refused: {body}");

	let (txn_id, body) = recv_txn(transactions).await?;
	let events = carried(&parse(&body)?);
	let ids: Vec<_> = events
		.iter()
		.map(|event| event["event_id"].as_str())
		.collect();

	assert_eq!(ids, [Some(event_id.as_str())], "not the invite alone");

	Ok(txn_id)
}

/// Reads the room privately through each route, then publicly.
///
/// Two more appservices follow the room. The one that claims the reader gets all
/// three receipts, and the one that claims the author only the public one.
#[implement(Bridged, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn private_receipts(&self) -> Result {
	let first = self
		.author
		.send_text(self.room_id, "first", "read by receipt")
		.await?;

	let second = self
		.author
		.send_text(self.room_id, "second", "read by marker")
		.await?;

	let mut stubs = JoinSet::new(); // aborts the stubs on every way out
	let mut reads = self
		.follower(&mut stubs, "reader", "@_delivery_bridged:.*")
		.await?;

	let mut others = self
		.follower(&mut stubs, "other", "@author:.*")
		.await?;

	let receipt = |kind: &str, event_id: &EventId| {
		room_path(self.room_id, &format!("receipt/{kind}/{event_id}"))
	};

	self.bridged
		.post(&receipt("m.read.private", &first), &json!({}))
		.await?;

	self.bridged
		.post(&room_path(self.room_id, "read_markers"), &json!({ "m.read.private": second }))
		.await?;

	self.bridged
		.post(&receipt("m.read", &second), &json!({}))
		.await?;

	let reader = self.bridged_id;
	let read = |event_id: &EventId, kind: &str| {
		(event_id.to_string(), kind.to_owned(), reader.to_string())
	};

	let all = [
		read(&first, "m.read.private"),
		read(&second, "m.read.private"),
		read(&second, "m.read"),
	];

	let received = self.receipts(&mut reads, all.len()).await?;

	assert_eq!(received, all, "not what the reader's appservice gets");

	let received = self.receipts(&mut others, 1).await?;

	assert_eq!(received, all[2..], "not what the other appservice gets");

	Ok(())
}

/// Registers an appservice that receives ephemeral events.
///
/// Its stub joins the set, and the transactions sent to it come back.
#[implement(Bridged, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn follower(&self, stubs: &mut JoinSet<()>, id: &str, users: &str) -> Result<Transactions> {
	let listener = TcpListener::bind("127.0.0.1:0").await?;
	let url = format!("http://{}", listener.local_addr()?);
	let (sender, transactions) = unbounded_channel();
	let bridge = Stub {
		id,
		url: &url,
		sender_localpart: id,
		users,
		msc3202: false,
		ephemeral: true,
	};

	stubs.spawn(serve(listener, sender));
	register_stub(self.services, &bridge).await?;

	Ok(transactions)
}

/// Receives transactions until they carry this many receipts for the room.
///
/// All receipts of the last transaction are returned, so one too many shows. Any
/// other ephemeral event fails the test, and room events are passed over.
#[implement(Bridged, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn receipts(&self, transactions: &mut Transactions, count: usize) -> Result<Vec<Receipt>> {
	try_unfold((transactions, 0_usize), async |(transactions, found)| {
		if found >= count {
			return Ok(None);
		}

		let (_, body) = recv_txn(transactions).await?;
		let receipts: Vec<_> = parse(&body)?["ephemeral"]
			.as_array()
			.into_iter()
			.flatten()
			.inspect(|event| {
				assert_eq!(event["type"], "m.receipt", "{event}");
				assert_eq!(event["room_id"], self.room_id.as_str(), "{event}");
				assert!(receipts_in(event).next().is_some(), "an empty receipt: {event}");
			})
			.flat_map(receipts_in)
			.collect();

		let found = found.saturating_add(receipts.len());

		Ok(Some((receipts, (transactions, found))))
	})
	.try_concat()
	.await
}

/// Every receipt an ephemeral event holds, whoever's and of whatever kind.
///
/// One the appservice should not have must show, so none is passed over. A receipt
/// without a time fails the test.
fn receipts_in(event: &Value) -> impl Iterator<Item = Receipt> {
	entries(&event["content"])
		.flat_map(|(event_id, kinds)| entries(kinds).map(move |kind| (event_id, kind)))
		.flat_map(|(event_id, (kind, readers))| {
			entries(readers).map(move |(reader, receipt)| {
				assert!(receipt["ts"].is_u64(), "no time in {receipt}");

				(event_id.to_owned(), kind.to_owned(), reader.to_owned())
			})
		})
}

fn entries(object: &Value) -> impl Iterator<Item = (&String, &Value)> {
	object.as_object().into_iter().flatten()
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
	sign_pdu(self.services, self.author_id, self.room_id, PduBuilder::timeline(content)).await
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
