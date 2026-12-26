//! Transactions holding an item the server cannot parse.
//!
//! Ruma refuses to sign such a body, so these tests write the text themselves
//! and sign it as Synapse does.

use std::{iter::repeat_with, pin::pin};

use futures::{StreamExt, TryStreamExt, future::join_all};
use serde_json::{Value, json, value::RawValue as RawJsonValue};
use tuwunel_core::{
	Err, Result,
	http::{HeaderValue, header::AUTHORIZATION},
	implement, is_equal_to,
	itertools::Itertools,
	ruma::{
		CanonicalJsonObject, DeviceId, EventId, OwnedEventId, OwnedServerSigningKeyId, RoomId,
		RoomVersionId, UserId, api::federation::authentication::XMatrix,
		events::room::message::RoomMessageEventContent, serde::Base64, signatures::KeyPair,
	},
	utils::stream::ReadyExt,
};
use tuwunel_matrix::pdu::PduBuilder;
use tuwunel_service::{Services, users::NewDevice};

use super::{
	client::{Client, register},
	fixture::boot,
	overlap::overlapped,
	sign::sign,
};

const TOKEN: &str = "transaction-items-test-access-token";

// Parallel boots share one tracing registry, which holds at most 4096 threads.
const POOL_CAP: &str = "database.pool.max_workers=64";

// Canonical JSON holds no fractional number.
const FRACTION: &str = r#"{"n":1.5}"#;

const WITNESS: &str = r#"{"n":"witness"}"#;

/// The server under test, playing the peer that sends it transactions.
///
/// It signs with its own key, which it needs no lookup to verify, and the user
/// is both the sender and the recipient of every message.
struct Peer<'a> {
	services: &'a Services,
	base: &'a str,
	user_id: &'a UserId,
	device_id: &'a DeviceId,
}

/// The server skips a bad item, but verifies the entire transaction.
///
/// An item nested too deeply to parse, or holding a fraction, is left out while
/// the rest of its transaction is handled. None can be changed, added or removed.
#[test]
fn a_bad_item_costs_only_itself() -> Result {
	boot("transaction-items", ["logging.enable=false", POOL_CAP], exercise)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	let user_id = register(services, "items", TOKEN).await?;
	let client = Client { services, base, token: TOKEN };
	let room_id = client
		.create_room(&json!({ "preset": "public_chat" }))
		.await?;

	let (_, device_id, _) = services
		.users
		.find_from_access_token(TOKEN)
		.await?;

	let peer = Peer {
		services,
		base,
		user_id: &user_id,
		device_id: &device_id,
	};

	messages_are_judged_alone(&peer).await?;
	events_are_judged_alone(&peer, &room_id).await?;
	every_item_is_signed(&peer).await?;
	an_account_without_a_password_is_reached(&peer).await?;
	a_resent_message_arrives_once(&peer).await?;
	an_overlapping_resend_arrives_once(&peer).await
}

/// A to-device message arrives if its EDU parses alone.
///
/// The message's content sits four containers deep in the EDU, so it may nest
/// 123 of the 127 the parser allows.
#[tracing::instrument(level = "debug", skip_all)]
async fn messages_are_judged_alone(peer: &Peer<'_>) -> Result {
	let cases = [
		("whole", nested(1), true),
		("nested-122", nested(122), true),
		("nested-123", nested(123), true),
		("nested-124", nested(124), false),
		("nested-1000", nested(1000), false),
		("fraction", FRACTION.to_owned(), false),
	];

	for (name, content, arrives) in cases {
		let item = peer.message(name, "item", &content);
		let witness = peer.message(name, "witness", WITNESS);
		let body = peer.transaction(&[], &[&item, &witness]);
		let (status, answer) = peer.send(name, Some(&body), &body).await?;
		let expected: Vec<_> = arrives
			.then_some(content)
			.into_iter()
			.chain([WITNESS.to_owned()])
			.sorted_unstable()
			.collect();

		assert_eq!(status, 200, "{name}: {answer}");
		assert_eq!(peer.received(name).await, expected, "{name}");
	}

	Ok(())
}

/// An event is stored if it parses alone, and one left out has no result.
///
/// The event is a container itself, so its content may nest 126 of the 127 the
/// parser allows.
#[tracing::instrument(level = "debug", skip_all)]
async fn events_are_judged_alone(peer: &Peer<'_>, room_id: &RoomId) -> Result {
	let cases = [("event-125", 125, true), ("event-126", 126, true), ("event-127", 127, false)];

	for (name, levels, parses) in cases {
		let (item_id, item) = peer.event(room_id, &nested(levels)).await?;
		let (witness_id, results) = peer.push_witnessed(name, room_id, &item).await?;
		let expected = match parses {
			| true => json!({ &item_id: {}, &witness_id: {} }),
			| false => json!({ &witness_id: {} }),
		};

		assert_eq!(results, expected, "{name}");
		assert_eq!(peer.is_stored(&item_id).await, parses, "{name}");
	}

	// An event's ID covers its content only through the hash it carries.
	let (item_id, whole) = peer.event(room_id, WITNESS).await?;
	let fraction = whole.replace(WITNESS, FRACTION);
	let (witness_id, results) = peer
		.push_witnessed("event-fraction", room_id, &fraction)
		.await?;

	assert_ne!(fraction, whole, "the fixture holds no fraction");
	assert_eq!(results, json!({ &witness_id: {} }));
	assert!(!peer.is_stored(&item_id).await, "the event with a fraction was stored");

	Ok(())
}

/// A transaction altered after it was signed is refused, whichever item changed.
///
/// A signature over no content is refused the same way. The transaction sent as
/// it was signed comes last and arrives, so no refusal is the fixture's doing.
#[tracing::instrument(level = "debug", skip_all)]
async fn every_item_is_signed(peer: &Peer<'_>) -> Result {
	let name = "signed";
	let message = |role: &str, content: &str| peer.message(name, role, content);
	let transaction = |edus: &[&str]| peer.transaction(&[], edus);
	let first = message("first", FRACTION);
	let second = message("second", FRACTION);
	let witness = message("witness", WITNESS);
	let forged = message("witness", r#"{"n":"forged"}"#);
	let changed = message("second", r#"{"n":2.5}"#);
	let added = message("added", WITNESS);
	let signed = transaction(&[&first, &second, &witness]);
	let refused = [
		("witness changed", Some(&signed), transaction(&[&first, &second, &forged])),
		("bad item changed", Some(&signed), transaction(&[&first, &changed, &witness])),
		("bad item removed", Some(&signed), transaction(&[&first, &witness])),
		("item added", Some(&signed), transaction(&[&first, &second, &witness, &added])),
		("no content signed", None, signed.clone()),
	];

	for (case, content, body) in refused {
		let (status, answer) = peer
			.send(name, content.map(String::as_str), &body)
			.await?;

		assert_eq!(status, 403, "{case}: {answer}");
		assert!(peer.received(name).await.is_empty(), "{case}: an item was delivered");
	}

	let (status, answer) = peer.send(name, Some(&signed), &signed).await?;

	assert_eq!(status, 200, "{answer}");
	assert_eq!(peer.received(name).await, [WITNESS]);

	Ok(())
}

/// A message reaches a device of an account that has no password.
///
/// A guest's account is stored like that, and so is a deactivated one, which has
/// no device left.
#[tracing::instrument(level = "debug", skip_all)]
async fn an_account_without_a_password_is_reached(peer: &Peer<'_>) -> Result {
	let name = "passwordless";
	let users = &peer.services.users;
	let user_id = UserId::parse_with_server_name(name, peer.services.globals.server_name())?;

	users.create(&user_id, None, None).await?;

	let device_id = users
		.create_device(&user_id, NewDevice::default())
		.await?;

	let peer = Peer {
		user_id: &user_id,
		device_id: &device_id,
		..*peer
	};

	let body = peer.transaction(&[], &[&peer.message(name, "item", WITNESS)]);
	let (status, answer) = peer.send(name, Some(&body), &body).await?;

	assert_eq!(status, 200, "{answer}");
	assert_eq!(peer.received(name).await, [WITNESS]);

	Ok(())
}

/// A message arrives once, however its server's resends are cut.
///
/// The server keeps one record per sending server, with the IDs of its latest
/// transaction that brought a new message. An ID too long for the record still
/// arrives, and one sent twice at once arrives once.
#[tracing::instrument(level = "debug", skip_all)]
async fn a_resent_message_arrives_once(peer: &Peer<'_>) -> Result {
	let name = "resent";
	let long = "x".repeat(256);
	let steps: [(&str, &[&str], &[&str]); 6] = [
		("first", &["a", "b", "c"], &["a", "b", "c"]),
		("shorter", &["a"], &["a", "b", "c"]),
		("longer", &["b", "c", "d", "d"], &["a", "b", "c", "d"]),
		("empty", &[], &["a", "b", "c", "d"]),
		("after-empty", &["d"], &["a", "b", "c", "d"]),
		("long", &["e", &long], &["a", "b", "c", "d", "e", &long]),
	];

	for (step, sent, arrived) in steps {
		let content = |role: &&str| format!(r#"{{"n":"{role}"}}"#);
		let messages: Vec<_> = sent
			.iter()
			.map(|role| peer.message(name, role, &content(role)))
			.collect();

		let messages: Vec<_> = messages.iter().map(String::as_str).collect();
		let body = peer.transaction(&[], &messages);
		let (status, answer) = peer
			.send(&format!("{name}-{step}"), Some(&body), &body)
			.await?;

		let expected: Vec<_> = arrived.iter().map(content).collect();

		assert_eq!(status, 200, "{step}: {answer}");
		assert_eq!(peer.received(name).await, expected, "{step}");
	}

	let rows: Vec<_> = peer.services.db["userdevicetxnid_response"]
		.raw_stream()
		.map_ok(|(key, ids)| (key.to_vec(), ids.to_vec()))
		.try_collect()
		.await?;

	let key = [peer.services.globals.server_name().as_bytes(), b"\xFFto-device"].concat();

	assert_eq!(rows, [(key, b"resent-e".to_vec())], "one row, without the long ID");

	Ok(())
}

/// Copies of one transaction deliver its message once, however they overlap.
///
/// The sending server's record stays locked from the lookup to its replacement,
/// so the first copy delivers and the others find its record.
#[tracing::instrument(level = "debug", skip_all)]
async fn an_overlapping_resend_arrives_once(peer: &Peer<'_>) -> Result {
	let services = peer.services;
	let name = "overlap";
	let message = peer.message(name, "copied", WITNESS);
	let body = peer.transaction(&[], &[&message]);
	let copy = || peer.send(name, Some(&body), &body);
	let copies = pin!(join_all(repeat_with(copy).take(8)));
	let held = services
		.transaction_ids
		.lock_to_device_record(services.globals.server_name())
		.await;

	let Some(answers) = overlapped(services, copies, held).await else {
		return Err!("the copies did not wait for their server's record");
	};

	for answer in answers {
		let (status, answer) = answer?;

		assert_eq!(status, 200, "{answer}");
	}

	assert_eq!(peer.received(name).await, [WITNESS]);

	Ok(())
}

/// Writes an EDU carrying one message to all of the user's devices.
///
/// The case names the message's type, and the case and role its ID.
#[implement(Peer, params = "<'_>")]
fn message(&self, case: &str, role: &str, content: &str) -> String {
	let user_id = self.user_id;
	let messages = format!(r#"{{"{user_id}":{{"*":{content}}}}}"#);

	format!(
		r#"{{"content":{{"message_id":"{case}-{role}","messages":{messages},"sender":"{user_id}","type":"org.example.{case}"}},"edu_type":"m.direct_to_device"}}"#
	)
}

#[implement(Peer, params = "<'_>")]
fn transaction(&self, pdus: &[&str], edus: &[&str]) -> String {
	let ours = self.services.globals.server_name();
	let (pdus, edus) = (pdus.join(","), edus.join(","));

	format!(r#"{{"edus":[{edus}],"origin":"{ours}","origin_server_ts":1,"pdus":[{pdus}]}}"#)
}

/// Sends a transaction body under a signature over the given content.
///
/// The two differ when the body was altered on its way. The status and the raw
/// answer come back whatever the status.
#[implement(Peer, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all, fields(%name))]
async fn send(&self, name: &str, signed: Option<&str>, body: &str) -> Result<(u16, String)> {
	let path = format!("/_matrix/federation/v1/send/{name}");
	let signature = self.signature(&path, signed)?;
	let response = self
		.services
		.client
		.clients
		.default
		.put(format!("{}{path}", self.base))
		.header(AUTHORIZATION, HeaderValue::from(&signature))
		.body(body.to_owned())
		.send()
		.await?;

	let status = response.status().as_u16();
	let answer = response.text().await?;

	Ok((status, answer))
}

/// Signs a request with the content's text written into it as it is.
///
/// Synapse signs the text it sends, so what this server cannot parse is still
/// covered as it was written.
#[implement(Peer, params = "<'_>")]
fn signature(&self, path: &str, content: Option<&str>) -> Result<XMatrix> {
	let ours = self.services.globals.server_name();
	let content = content
		.map(|content| format!(r#""content":{content},"#))
		.unwrap_or_default();

	let request = format!(
		r#"{{{content}"destination":"{ours}","method":"PUT","origin":"{ours}","uri":"{path}"}}"#
	);

	let (key_id, signature) = self
		.services
		.server_keys
		.keypair()
		.sign(request.as_bytes())
		.into_parts();

	let key_id = OwnedServerSigningKeyId::try_from(key_id.as_str())?;

	Ok(XMatrix::new(ours.to_owned(), ours.to_owned(), key_id, Base64::new(signature)))
}

#[implement(Peer, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all, fields(%case))]
async fn received(&self, case: &str) -> Vec<String> {
	let kind = format!("org.example.{case}");

	self.services
		.users
		.get_to_device_events(self.user_id, self.device_id, None, None)
		.map(|(_, event)| event)
		.ready_filter(|event| {
			event
				.get_field::<String>("type")
				.is_ok_and(is_equal_to!(Some(kind.clone())))
		})
		.map(|event| {
			event
				.get_field::<&RawJsonValue>("content")
				.ok()
				.flatten()
				.map(RawJsonValue::get)
				.map(ToOwned::to_owned)
				.expect("a stored message has readable content")
		})
		.collect::<Vec<_>>()
		.await
		.into_iter()
		.sorted_unstable()
		.collect()
}

#[implement(Peer, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all, fields(%room_id))]
async fn event(&self, room_id: &RoomId, content: &str) -> Result<(OwnedEventId, String)> {
	let &Self { services, user_id, .. } = self;
	let version = services.state.get_room_version(room_id).await?;
	let placeholder = RoomMessageEventContent::text_plain("replaced");
	let builder = PduBuilder::timeline(&placeholder);
	let (_, event) = sign(services, user_id, room_id, builder).await?;
	let content = serde_json::from_str(content)?;
	let (event_id, event) = with_content(services, event, content, &version)?;
	let pdu = services
		.federation
		.format_pdu_into(event, Some(&version))
		.await;

	Ok((event_id, pdu.get().to_owned()))
}

/// Replaces an event's content and signs it again.
///
/// The client API refuses content too deep to federate, so an event nested
/// deeper is made here.
fn with_content(
	services: &Services,
	mut event: CanonicalJsonObject,
	content: CanonicalJsonObject,
	version: &RoomVersionId,
) -> Result<(OwnedEventId, CanonicalJsonObject)> {
	event.insert("content".into(), content.into());

	let event_id = services
		.server_keys
		.gen_id_hash_and_sign_event(&mut event, version)?;

	Ok((event_id, event))
}

/// Sends an event with a witness after it, and returns the witness's ID and the
/// result of each.
///
/// The witness must be stored, whatever becomes of the event before it.
#[implement(Peer, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all, fields(%name))]
async fn push_witnessed(
	&self,
	name: &str,
	room_id: &RoomId,
	item: &str,
) -> Result<(OwnedEventId, Value)> {
	let (witness_id, witness) = self.event(room_id, WITNESS).await?;
	let body = self.transaction(&[item, &witness], &[]);
	let (status, answer) = self.send(name, Some(&body), &body).await?;

	assert_eq!(status, 200, "{name}: {answer}");
	assert!(self.is_stored(&witness_id).await, "{name}: the witness was lost");

	let answer: Value = serde_json::from_str(&answer)?;

	Ok((witness_id, answer["pdus"].clone()))
}

#[implement(Peer, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all, fields(%event_id))]
async fn is_stored(&self, event_id: &EventId) -> bool {
	let timeline = &self.services.timeline;

	timeline.get_pdu_id(event_id).await.is_ok() && timeline.get_pdu_json(event_id).await.is_ok()
}

/// Writes an object nesting `levels` containers, counting itself.
///
/// The parser allows 127 in all, those around the object included.
fn nested(levels: usize) -> String {
	let wrapped = levels.saturating_sub(1);

	format!("{}{{}}{}", r#"{"n":"#.repeat(wrapped), "}".repeat(wrapped))
}
