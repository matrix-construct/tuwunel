mod events;

use std::{
	collections::BTreeMap,
	env::temp_dir,
	fs::{remove_file, write},
	net::{Ipv4Addr, Ipv6Addr},
	path::{Path, PathBuf},
	pin::pin,
	sync::Mutex,
	time::Duration,
};

use futures::{
	StreamExt,
	future::{Either, join, ready, select},
	stream::unfold,
};
use http::StatusCode;
use reqwest::{Client, redirect::Policy};
use ruma::{
	RoomId, UserId,
	api::{error::ErrorKind, federation::membership::RawStrippedState},
	device_id, event_id,
	events::TimelineEventType,
	room_alias_id, room_id, user_id,
};
use rustls::crypto::aws_lc_rs::default_provider;
use serde_json::{Value as JsonValue, from_str, from_value, json, to_string, to_value};
use tokio::{
	io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
	net::{TcpListener, TcpStream},
	sync::oneshot::{Receiver as Answer, channel},
	time::timeout,
};
use tuwunel_core::{
	Error,
	config::antispam::{Callback, Callbacks, Receiver, Receivers},
	err,
	utils::random_string,
};
use tuwunel_matrix::PduEvent;

use super::{
	Body, EventBody, Metrics, Question, Refusal, RefusalKind, Verdicts,
	metrics::Counters,
	request::{Verdict, classify, post},
	unasked, walk,
};
use crate::test_utils::{pdu_json, with_field, with_state_key};

/// A verdict reduced to what the classifier table compares.
///
/// A fault's cause is left out, so each row states only the class and a
/// deny's text.
#[derive(Debug, PartialEq)]
enum Class<'a> {
	Allow,
	Deny(Option<&'a str>),
	Fault,
}

/// One request as the listener read it, for a test to assert on.
struct Recorded {
	line: String,
	headers: BTreeMap<String, String>,
	body: Vec<u8>,
}

const SECRET: &str = "s3cret";

const WAIT: Duration = Duration::from_secs(5);

const HTML: &str = "<!DOCTYPE html><html><head><title>Error</title></head><body><pre>Cannot \
                    POST /api/1/spam_check/accept_make_join</pre></body></html>";

#[test]
fn classify_reads_every_receiver_answer() {
	let rows: &[(u16, &str, Class<'_>)] = &[
		(200, "{}", Class::Allow),
		(200, "{}\n", Class::Allow),
		(
			403,
			"{\"errcode\":\"M_FORBIDDEN\",\"error\":\"You're not allowed to send invites\"}\n",
			Class::Deny(Some("You're not allowed to send invites")),
		),
		(
			400,
			r#"{"errcode":"M_FORBIDDEN","error":"You are not allowed to send invitations to this homeserver"}"#,
			Class::Deny(Some("You are not allowed to send invitations to this homeserver")),
		),
		(
			400,
			r#"{"errcode":"M_NOT_JSON","error":"Antispam request error: invalid JSON"}"#,
			Class::Fault,
		),
		(
			400,
			r#"{"errcode":"M_INVALID_PARAM","error":"Error handling inviter, invitee, and room_id"}"#,
			Class::Fault,
		),
		(400, r#"{"error":"x"}"#, Class::Fault),
		(400, r#"{"errcode":7}"#, Class::Fault),
		(403, r#"{"errcode":"M_UNKNOWN","error":"x"}"#, Class::Deny(Some("x"))),
		(403, r#"{"errcode":"M_FORBIDDEN"}"#, Class::Deny(None)),
		(
			401,
			r#"{"errcode":"M_UNKNOWN_TOKEN","error":"Invalid authorization token"}"#,
			Class::Fault,
		),
		(
			404,
			r#"{"errcode":"M_NOT_FOUND","error":"Antispam configuration issue: policy list not found"}"#,
			Class::Fault,
		),
		(
			404,
			r#"{"errcode":"M_UNRECOGNIZED","error":"Unrecognized endpoint"}"#,
			Class::Fault,
		),
		(
			405,
			r#"{"errcode":"M_UNRECOGNIZED","error":"Invalid method for endpoint"}"#,
			Class::Fault,
		),
		(307, "", Class::Fault),
		(401, "Missing access token", Class::Fault),
		(404, HTML, Class::Fault),
		(413, HTML, Class::Fault),
		(400, HTML, Class::Fault),
		(429, r#"{"errcode":"M_LIMIT_EXCEEDED","error":"x"}"#, Class::Fault),
		(413, r#"{"errcode":"M_TOO_LARGE","error":"x"}"#, Class::Fault),
		(409, r#"{"errcode":"M_UNKNOWN","error":"x"}"#, Class::Fault),
		(500, r#"{"errcode":"M_UNKNOWN","error":"x"}"#, Class::Fault),
		(502, r#"{"errcode":"M_UNKNOWN","error":"x"}"#, Class::Fault),
		(200, HTML, Class::Fault),
		(200, "", Class::Fault),
		(403, "[]", Class::Fault),
		(403, "\"x\"", Class::Fault),
		(403, "null", Class::Fault),
	];

	for (status, body, expected) in rows {
		let status = StatusCode::from_u16(*status).expect("valid status");
		let verdict = classify(status, body.as_bytes());

		assert_eq!(&class(&verdict), expected, "{status} {body}");
	}
}

#[test]
fn classify_faults_on_invalid_utf8() {
	let verdict = classify(StatusCode::OK, b"\"\xff\"");

	assert!(matches!(verdict, Verdict::Fault(_)), "{verdict:?}");
}

#[tokio::test]
async fn post_sends_the_module_request() {
	let client = client();
	let (listener, base) = listen().await;
	let receiver = Receiver {
		base_url: format!("{base}/antispam/"),
		..receiver()
	};

	let (inviter, invitee, room_id) = parties();
	let body = Body::Invite { inviter, invitee, room_id };
	let (recorded, verdict) = join(
		serve(&listener, answered("HTTP/1.1 200 OK", "{}")),
		post(&client, &receiver, Callback::UserMayInvite, &body),
	)
	.await;

	assert_eq!(class(&verdict), Class::Allow);
	assert_eq!(recorded.line, "POST /antispam/user_may_invite HTTP/1.1");
	assert_eq!(recorded.headers["content-type"], "application/json");
	assert_eq!(recorded.headers["accept"], "application/json");
	assert_eq!(recorded.headers["authorization"], format!("Bearer {SECRET}"));

	let sent: JsonValue = serde_json::from_slice(&recorded.body).expect("JSON body");

	assert_eq!(sent, json!({"inviter": inviter, "invitee": invitee, "room_id": room_id}));
}

#[tokio::test]
async fn post_faults_an_oversized_answer() {
	let client = client();
	let (listener, base) = listen().await;
	let receiver = Receiver { base_url: base, ..receiver() };
	let oversized = format!("{{}}{}", " ".repeat(64 * 1024 - 1));

	let (_, verdict) = join(
		serve(&listener, answered("HTTP/1.1 200 OK", &oversized)),
		post(&client, &receiver, Callback::UserMayJoinRoom, &join_body()),
	)
	.await;

	assert_eq!(class(&verdict), Class::Fault);
}

#[tokio::test]
async fn post_faults_after_the_receiver_timeout() {
	let client = client();
	let (listener, base) = listen().await;
	let receiver = Receiver { base_url: base, timeout: 1, ..receiver() };
	let (_held, answer) = channel();
	let body = join_body();
	let serving = pin!(serve(&listener, answer));
	let posting = pin!(post(&client, &receiver, Callback::UserMayJoinRoom, &body));

	let verdict = match timeout(WAIT, select(serving, posting)).await {
		| Ok(Either::Right((verdict, _))) => verdict,
		| Ok(Either::Left(_)) => panic!("the listener finished before the request"),
		| Err(_) => panic!("the request outlived its timeout"),
	};

	assert_eq!(class(&verdict), Class::Fault);
}

#[tokio::test]
async fn post_faults_a_refused_connection() {
	let client = client();
	let (listener, base) = listen().await;

	drop(listener);

	let receiver = Receiver { base_url: base, ..receiver() };
	let verdict = post(&client, &receiver, Callback::UserMayJoinRoom, &join_body()).await;

	assert_eq!(class(&verdict), Class::Fault);
}

#[tokio::test]
async fn post_faults_a_tls_failure() {
	let client = client();
	let (listener, base) = listen().await;
	let base_url = base.replacen("http://", "https://", 1);
	let receiver = Receiver { base_url, ..receiver() };

	let ((), verdict) = join(
		async { drop(listener.accept().await) },
		post(&client, &receiver, Callback::UserMayJoinRoom, &join_body()),
	)
	.await;

	assert_eq!(class(&verdict), Class::Fault);
}

#[tokio::test]
async fn post_sends_nothing_without_a_secret() {
	let client = client();
	let (listener, base) = listen().await;
	let file = secret_file("");
	let receiver = with_secret_file(base, &file);
	let verdict = post(&client, &receiver, Callback::UserMayJoinRoom, &join_body()).await;
	let connected = timeout(Duration::from_millis(200), listener.accept()).await;

	remove_file(file).ok();

	assert_eq!(class(&verdict), Class::Fault);
	assert!(connected.is_err(), "a request was sent without a secret");
}

#[tokio::test]
async fn post_reads_the_secret_file_per_call() {
	let client = client();
	let (listener, base) = listen().await;
	let file = secret_file("first");
	let receiver = with_secret_file(base, &file);
	let body = join_body();
	let ask = || post(&client, &receiver, Callback::UserMayJoinRoom, &body);
	let (first, _) = join(serve(&listener, answered("HTTP/1.1 200 OK", "{}")), ask()).await;

	write(&file, "second\n").expect("secret file rewritten");

	let (second, _) = join(serve(&listener, answered("HTTP/1.1 200 OK", "{}")), ask()).await;

	remove_file(file).ok();

	assert_eq!(first.headers["authorization"], "Bearer first");
	assert_eq!(second.headers["authorization"], "Bearer second");
}

#[test]
fn bodies_carry_the_contract_keys() {
	let (inviter, invitee, room_id) = parties();
	let invite = Body::Invite { inviter, invitee, room_id };

	assert_eq!(
		to_value(&invite).expect("serialized"),
		json!({"inviter": inviter, "invitee": invitee, "room_id": room_id}),
	);

	let joined = Body::Join {
		user: invitee,
		room: room_id,
		is_invited: true,
	};

	assert_eq!(
		to_value(&joined).expect("serialized"),
		json!({"user": invitee, "room": room_id, "is_invited": true}),
	);

	let make_join = Body::MakeJoin { user: invitee, room: room_id };

	assert_eq!(
		to_value(&make_join).expect("serialized"),
		json!({"user": invitee, "room": room_id})
	);

	let signed = event_id!("$Signed1234567890abcdefghijklmnopqrstuvwxyz0");
	let content = json!({"membership": "invite"});
	let member = pdu_json(signed, room_id, inviter, &TimelineEventType::RoomMember, &content);

	let pdu: PduEvent = from_value(with_state_key(member, invitee.as_str())).expect("PDU");
	let stripped = r#"{"type":"m.room.create","state_key":"","sender":"@a:remote.test","content":{"room_version":"11"}}"#;
	let state: Vec<RawStrippedState> =
		from_str(&format!("[{stripped}]")).expect("stripped state");

	let event = Body::Event { event: EventBody::invite(&pdu, &state) };

	let expected = json!({"event": {
		"content": content,
		"event_id": signed,
		"origin_server_ts": 1,
		"room_id": room_id,
		"sender": inviter,
		"state_key": invitee,
		"type": "m.room.member",
		"unsigned": {"invite_room_state": [from_str::<JsonValue>(stripped).expect("JSON")]},
	}});

	assert_eq!(to_value(&event).expect("serialized"), expected);
	assert!(
		to_string(&event)
			.expect("serialized")
			.contains(stripped)
	);

	let checked = Body::Event { event: EventBody::new(&pdu) };
	let checked = to_value(&checked).expect("serialized");

	assert_eq!(checked["event"]["unsigned"], json!({}));
	assert_eq!(checked["event"]["event_id"], json!(signed));
}

/// The room callbacks send the module's keys and no others.
///
/// Creation sends the user alone, alias creation adds the alias as its
/// string, and publication adds the room's ID.
#[test]
fn room_bodies_carry_the_contract_keys() {
	let (user_id, _, room_id) = parties();
	let room_alias = room_alias_id!("#spam:example.test");
	let bodies = [
		(Body::CreateRoom { user_id }, json!({"user_id": user_id})),
		(
			Body::CreateRoomAlias { user_id, room_alias },
			json!({"user_id": user_id, "room_alias": "#spam:example.test"}),
		),
		(
			Body::PublishRoom { user_id, room_id },
			json!({"user_id": user_id, "room_id": room_id}),
		),
	];

	for (body, expected) in bodies {
		assert_eq!(to_value(&body).expect("serialized"), expected);
	}
}

/// A login body sends every key.
///
/// An absent value is `null`, never a missing key, and the request info is a
/// list holding one agent and address pair.
#[test]
fn login_bodies_carry_the_contract_keys() {
	let (user_id, ..) = parties();
	let device_id = device_id!("DEV1");
	let full = Body::Login {
		user_id,
		device_id: Some(device_id),
		initial_display_name: Some("Phone"),
		request_info: [(Some("agent/1"), Ipv4Addr::new(192, 0, 2, 1).into())],
		auth_provider_id: Some("idp-x"),
	};

	let bare = Body::Login {
		user_id,
		device_id: None,
		initial_display_name: None,
		request_info: [(None, Ipv6Addr::LOCALHOST.into())],
		auth_provider_id: None,
	};

	let full_keys = json!({
		"user_id": user_id,
		"device_id": "DEV1",
		"initial_display_name": "Phone",
		"request_info": [["agent/1", "192.0.2.1"]],
		"auth_provider_id": "idp-x",
	});

	let bare_keys = json!({
		"user_id": user_id,
		"device_id": null,
		"initial_display_name": null,
		"request_info": [[null, "::1"]],
		"auth_provider_id": null,
	});

	for (body, expected) in [(full, full_keys), (bare, bare_keys)] {
		assert_eq!(to_value(&body).expect("serialized"), expected);
	}
}

/// An event check sends the PDU's own fields less its graph, hashes and
/// signatures.
///
/// The stored `unsigned` stays home: its transaction and device keys are the
/// sender's alone, so the body carries an empty object in its place.
#[test]
fn event_bodies_carry_the_module_keys() {
	let (sender, _, room_id) = parties();
	let event_id = event_id!("$message");
	let content = json!({"msgtype": "m.text", "body": "hello"});
	let unsigned = json!({"transaction_id": "txn", "org.tuwunel.device_id": "DEVICE"});
	let message = pdu_json(event_id, room_id, sender, &TimelineEventType::RoomMessage, &content);
	let message = with_field(message, "unsigned", unsigned);
	let expected = json!({"event": {
		"content": content,
		"event_id": event_id,
		"origin_server_ts": 1,
		"room_id": room_id,
		"sender": sender,
		"type": "m.room.message",
		"unsigned": {},
	}});

	assert_eq!(checked(message.clone()), expected);

	let duration = json!({"duration_ms": 60_000});
	let target = event_id!("$target");
	let topic = pdu_json(
		event_id,
		room_id,
		sender,
		&TimelineEventType::RoomTopic,
		&json!({"topic": "t"}),
	);

	let redaction =
		pdu_json(event_id, room_id, sender, &TimelineEventType::RoomRedaction, &json!({}));

	let topic = checked(with_state_key(topic, ""));
	let sticky = checked(with_field(message.clone(), "sticky", duration.clone()));
	let unstable = checked(with_field(message, "msc4354_sticky", duration.clone()));
	let redaction = checked(with_field(redaction, "redacts", json!(target)));

	assert_eq!(topic["event"]["state_key"], json!(""));
	assert_eq!(sticky["event"]["sticky"], duration);
	assert_eq!(sticky["event"].get("msc4354_sticky"), None);
	assert_eq!(unstable["event"]["msc4354_sticky"], duration);
	assert_eq!(unstable["event"].get("sticky"), None);
	assert_eq!(redaction["event"]["redacts"], json!(target));
}

fn checked(pdu: JsonValue) -> JsonValue {
	let pdu: PduEvent = from_value(pdu).expect("PDU");

	to_value(Body::Event { event: EventBody::new(&pdu) }).expect("serialized")
}

/// Redactions and power events are never asked about; every other event is.
///
/// Power events follow state resolution's definition, so a member's own
/// leave is asked about while a kick or a ban is not.
#[test]
fn redactions_and_power_events_are_unasked() {
	let (alice, bob, room_id) = parties();
	let event = |sender: &UserId, kind: TimelineEventType, content: JsonValue| {
		pdu_json(event_id!("$event"), room_id, sender, &kind, &content)
	};

	let member = |membership: &str, state_key: &UserId| {
		let content = json!({"membership": membership});

		with_state_key(event(alice, TimelineEventType::RoomMember, content), state_key.as_str())
	};

	let state = |kind, state_key| with_state_key(event(alice, kind, json!({})), state_key);
	let excluded = [
		event(alice, TimelineEventType::RoomRedaction, json!({})),
		state(TimelineEventType::RoomPowerLevels, ""),
		state(TimelineEventType::RoomJoinRules, ""),
		state(TimelineEventType::RoomCreate, ""),
		member("ban", bob),
		member("leave", bob),
	];

	let asked = [
		event(alice, TimelineEventType::RoomMessage, json!({"body": "hi"})),
		state(TimelineEventType::RoomTopic, ""),
		member("leave", alice),
		member("join", alice),
	];

	for pdu in excluded {
		assert!(unasked(&from_value(pdu.clone()).expect("PDU")), "{pdu}");
	}

	for pdu in asked {
		assert!(!unasked(&from_value(pdu.clone()).expect("PDU")), "{pdu}");
	}
}

#[test]
fn callback_names_round_trip() {
	for callback in Callback::ALL {
		let name = format!("\"{}\"", callback.as_str());

		assert_eq!(from_str::<Callback>(&name).expect("known name"), callback);
	}

	assert_eq!(Callback::UserMaySend3pidInvite.as_str(), "user_may_send_3pid_invite");
}

#[test]
fn callback_indexes_are_their_positions() {
	for (position, callback) in Callback::ALL.into_iter().enumerate() {
		assert_eq!(usize::from(callback), position, "{callback:?}");
	}
}

#[tokio::test]
async fn walk_asks_in_key_order_and_stops_at_a_refusal() {
	let receivers = receivers(&["b", "a", "c"]);
	let asked = Mutex::new(Vec::new());
	let script = |receiver: &Receiver| match receiver.base_url.as_str() {
		| "b" => Verdict::Deny(Some("no".to_owned())),
		| _ => Verdict::Allow,
	};

	let refused = scripted(&receivers, &asked, script).await;

	assert_eq!(*asked.lock().expect("unpoisoned"), ["a", "b"]);
	assert!(matches!(
		refused,
		Err(Refusal { kind: RefusalKind::Denied(Some(text)), .. }) if text == "no"
	));
}

#[tokio::test]
async fn walk_continues_past_an_open_fault() {
	let failing = |id: &str, open| Receiver {
		base_url: id.to_owned(),
		fail_open: [(Callback::UserMayJoinRoom, open)].into(),
		..receiver()
	};

	let receivers: Receivers = [
		("a".into(), failing("a", true)),
		("b".into(), failing("b", false)),
		("c".into(), failing("c", false)),
	]
	.into();

	let asked = Mutex::new(Vec::new());
	let refused = scripted(&receivers, &asked, |_| Verdict::Fault(err!("scripted fault"))).await;

	assert_eq!(*asked.lock().expect("unpoisoned"), ["a", "b"]);
	assert!(matches!(refused, Err(Refusal { kind: RefusalKind::Unavailable, .. })));
}

#[tokio::test]
async fn walk_skips_a_receiver_without_the_callback() {
	let invites_only = Receiver {
		base_url: "a".to_owned(),
		enabled_callbacks: Some(Callbacks::from_slice(&[Callback::UserMayInvite])),
		..receiver()
	};

	let receivers: Receivers = [
		("a".into(), invites_only),
		("b".into(), Receiver { base_url: "b".to_owned(), ..receiver() }),
	]
	.into();

	let asked = Mutex::new(Vec::new());
	let result = scripted(&receivers, &asked, |_| Verdict::Allow).await;

	assert_eq!(*asked.lock().expect("unpoisoned"), ["b"]);

	result.expect("every receiver asked allowed");
}

#[tokio::test]
async fn counts_land_once_per_receiver_asked() {
	let asked = [
		Callback::UserMayInvite,
		Callback::UserMayJoinRoom,
		Callback::FederatedUserMayInvite,
	];

	let counted = |id: &str, open| {
		let enabled_callbacks = Some(Callbacks::from_slice(&asked));
		let fail_open = Callback::ALL
			.map(|callback| (callback, open))
			.into();

		let receiver = Receiver {
			base_url: id.to_owned(),
			enabled_callbacks,
			fail_open,
			..receiver()
		};

		(id.into(), receiver)
	};

	let receivers: Receivers =
		[counted("a", true), counted("b", true), counted("c", false)].into();

	let counters = Counters::default();
	let join = |receiver: &Receiver| match receiver.base_url.as_str() {
		| "b" => Verdict::Deny(None),
		| _ => Verdict::Allow,
	};

	walked(&receivers, Callback::UserMayInvite, &counters, |_| {
		Verdict::Fault(err!("scripted fault"))
	})
	.await
	.expect_err("the closed fault refuses");

	walked(&receivers, Callback::UserMayJoinRoom, &counters, join)
		.await
		.expect_err("the deny refuses");

	walked(&receivers, Callback::FederatedUserMayInvite, &counters, |_| Verdict::Allow)
		.await
		.expect("every receiver allowed");

	let expected = Metrics(Callback::ALL.map(|callback| match callback {
		| Callback::UserMayInvite => Verdicts {
			fault_open: 2,
			fault_closed: 1,
			..Verdicts::default()
		},
		| Callback::UserMayJoinRoom => Verdicts {
			allowed: 1,
			denied: 1,
			..Verdicts::default()
		},
		| Callback::FederatedUserMayInvite => Verdicts { allowed: 3, ..Verdicts::default() },
		| _ => Verdicts::default(),
	}));

	let metrics = counters.snapshot();

	assert_eq!(metrics, expected);
	assert_eq!(counters.snapshot(), metrics, "reading does not reset");
	assert_eq!(metrics[Callback::UserMayInvite].asks(), 3);
	assert_eq!(metrics[Callback::UserMayJoinRoom].asks(), 2);
	assert_eq!(metrics[Callback::FederatedUserMayInvite].asks(), 3);
}

#[test]
fn deny_answers_forbidden_with_the_receiver_text() {
	let denied = |callback, text: Option<&str>| {
		Error::from(Refusal {
			callback,
			kind: RefusalKind::Denied(text.map(ToOwned::to_owned)),
		})
	};

	let error = denied(Callback::UserMayInvite, Some("You're not allowed to send invites"));

	assert_eq!(error.status_code(), StatusCode::FORBIDDEN);
	assert!(matches!(error.kind(), ErrorKind::Forbidden), "{error:?}");
	assert_eq!(error.sanitized_message(), "M_FORBIDDEN: You're not allowed to send invites");

	for callback in Callback::ALL {
		let error = denied(callback, None);

		assert_eq!(error.status_code(), StatusCode::FORBIDDEN);
		assert_eq!(error.sanitized_message(), format!("M_FORBIDDEN: {}", callback.refusal()));
	}

	assert_eq!(
		denied(Callback::FederatedUserMayInvite, None).sanitized_message(),
		"M_FORBIDDEN: This invite was refused by the server's antispam service.",
	);

	assert_eq!(
		denied(Callback::UserMayJoinRoom, None).sanitized_message(),
		"M_FORBIDDEN: This join was refused by the server's antispam service.",
	);

	let refusals = [
		(Callback::UserMayCreateRoom, "This room creation was refused"),
		(Callback::UserMayCreateRoomAlias, "This room alias was refused"),
		(Callback::UserMayPublishRoom, "Publishing this room was refused"),
		(Callback::CheckLoginForSpam, "This login was refused"),
	];

	for (callback, text) in refusals {
		assert_eq!(
			denied(callback, None).sanitized_message(),
			format!("M_FORBIDDEN: {text} by the server's antispam service."),
		);
	}
}

/// A closed fault is 403 `M_UNKNOWN`, except a 503 for an event check.
///
/// An event check answers only local clients, which retry a 503, while the
/// other callbacks also answer remote servers, which back off on one.
#[test]
fn closed_fault_answers_unknown() {
	for callback in Callback::ALL {
		let error = Error::from(Refusal { callback, kind: RefusalKind::Unavailable });
		let status = match callback {
			| Callback::CheckEventForSpam => StatusCode::SERVICE_UNAVAILABLE,
			| _ => StatusCode::FORBIDDEN,
		};

		assert_eq!(error.status_code(), status, "{callback:?}");
		assert!(matches!(error.kind(), ErrorKind::Unknown), "{error:?}");
		assert_eq!(
			error.sanitized_message(),
			"M_UNKNOWN: The server's antispam service is unavailable.",
		);
	}
}

#[test]
fn asked_names_the_callbacks_with_a_seat() {
	let asked: Vec<_> = Callback::ALL
		.into_iter()
		.filter(|callback| callback.asked())
		.collect();

	assert_eq!(asked, [
		Callback::UserMayInvite,
		Callback::UserMayJoinRoom,
		Callback::FederatedUserMayInvite,
		Callback::CheckEventForSpam,
		Callback::UserMayCreateRoom,
		Callback::UserMayCreateRoomAlias,
		Callback::UserMayPublishRoom,
		Callback::CheckLoginForSpam,
		Callback::AcceptMakeJoin,
	]);
}

#[test]
fn fail_open_defaults_by_callback() {
	let closed = [
		Callback::UserMayInvite,
		Callback::FederatedUserMayInvite,
		Callback::UserMaySend3pidInvite,
		Callback::AcceptMakeJoin,
	];

	for callback in Callback::ALL {
		assert_eq!(receiver().fails_open(callback), !closed.contains(&callback), "{callback:?}");
	}

	let fail_open = [
		(Callback::UserMayInvite, true),
		(Callback::UserMayJoinRoom, false),
		(Callback::AcceptMakeJoin, true),
	]
	.into();

	let flipped = Receiver { fail_open, ..receiver() };

	assert!(flipped.fails_open(Callback::UserMayInvite));
	assert!(!flipped.fails_open(Callback::UserMayJoinRoom));
	assert!(flipped.fails_open(Callback::AcceptMakeJoin));
}

fn class(verdict: &Verdict) -> Class<'_> {
	match verdict {
		| Verdict::Allow => Class::Allow,
		| Verdict::Deny(text) => Class::Deny(text.as_deref()),
		| Verdict::Fault(_) | Verdict::Skipped => Class::Fault,
	}
}

fn client() -> Client {
	default_provider().install_default().ok();

	Client::builder()
		.redirect(Policy::none())
		.build()
		.expect("client built")
}

#[tracing::instrument(level = "debug")]
async fn listen() -> (TcpListener, String) {
	let listener = TcpListener::bind("127.0.0.1:0")
		.await
		.expect("listener bound");

	let base = format!("http://{}", listener.local_addr().expect("bound address"));

	(listener, base)
}

/// Reads one request, then writes the answer the test sends.
///
/// A test holding the sender holds the answer back, and one dropping it
/// closes the connection unanswered.
#[tracing::instrument(level = "debug", skip_all)]
async fn serve(listener: &TcpListener, answer: Answer<String>) -> Recorded {
	let (recorded, mut stream) = request(listener).await;

	if let Ok(answer) = answer.await {
		stream
			.get_mut()
			.write_all(answer.as_bytes())
			.await
			.expect("answer written");
	}

	recorded
}

#[tracing::instrument(level = "debug", skip_all)]
async fn request(listener: &TcpListener) -> (Recorded, BufReader<TcpStream>) {
	let (stream, _) = listener.accept().await.expect("accepted");
	let mut stream = BufReader::new(stream);
	let line = read_line(&mut stream).await;
	let headers: BTreeMap<_, _> = unfold(&mut stream, async |stream| {
		let header = read_line(stream).await;
		let (name, value) = header.split_once(':')?;

		Some(((name.trim().to_ascii_lowercase(), value.trim().to_owned()), stream))
	})
	.collect()
	.await;

	let length = headers
		.get("content-length")
		.map_or(0, |length| length.parse().expect("numeric length"));

	let body = read_body(&mut stream, length).await;

	(Recorded { line, headers, body }, stream)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn read_line(stream: &mut BufReader<TcpStream>) -> String {
	let mut line = String::new(); // read_line out-param

	stream
		.read_line(&mut line)
		.await
		.expect("line read");

	line.trim_end().to_owned()
}

#[tracing::instrument(level = "debug", skip_all)]
async fn read_body(stream: &mut BufReader<TcpStream>, length: usize) -> Vec<u8> {
	let mut body = vec![0; length]; // read_exact out-param

	stream
		.read_exact(&mut body)
		.await
		.expect("body read");

	body
}

/// Builds a JSON answer for the listener to write once the request is read.
fn answered(status: &str, body: &str) -> Answer<String> { raw(&response(status, body)) }

/// A JSON answer that closes its connection.
///
/// The listener drops each connection it answers, so the client must not
/// keep it for the next request.
fn response(status: &str, body: &str) -> String {
	format!(
		"{status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: \
		 close\r\n\r\n{body}",
		body.len()
	)
}

/// Builds an answer the listener writes as given.
fn raw(answer: &str) -> Answer<String> {
	let (sender, answer_rx) = channel();

	sender.send(answer.to_owned()).ok();

	answer_rx
}

fn receiver() -> Receiver {
	Receiver {
		prefix: None,
		base_url: "http://receiver.test".to_owned(),
		brand: None,
		authorization: Some(SECRET.to_owned()),
		authorization_file: None,
		enabled_callbacks: Some(Callbacks::from_slice(&[
			Callback::UserMayInvite,
			Callback::UserMayJoinRoom,
		])),
		fail_open: BTreeMap::new(),
		timeout: 10,
		check_all_joins: false,
	}
}

fn parties() -> (&'static UserId, &'static UserId, &'static RoomId) {
	(
		user_id!("@inviter:example.test"),
		user_id!("@invitee:remote.test"),
		room_id!("!room:example.test"),
	)
}

fn join_body() -> Body<'static> {
	Body::Join {
		user: user_id!("@joiner:example.test"),
		room: room_id!("!room:example.test"),
		is_invited: false,
	}
}

fn secret_file(contents: &str) -> PathBuf {
	let path = temp_dir().join(format!("tuwunel-antispam-{}", random_string(16)));

	write(&path, contents).expect("secret file written");

	path
}

fn with_secret_file(base_url: String, file: &Path) -> Receiver {
	Receiver {
		base_url,
		authorization: None,
		authorization_file: Some(file.to_owned()),
		..receiver()
	}
}

/// Walks scripted verdicts, recording the order receivers were asked in.
///
/// Each receiver is named by its `base_url`, which the walk never reads.
async fn scripted<Script>(
	receivers: &Receivers,
	asked: &Mutex<Vec<String>>,
	script: Script,
) -> Result<(), Refusal>
where
	Script: Fn(&Receiver) -> Verdict + Sync,
{
	let counters = Counters::default();

	walked(receivers, Callback::UserMayJoinRoom, &counters, |receiver| {
		asked
			.lock()
			.expect("unpoisoned")
			.push(receiver.base_url.clone());

		script(receiver)
	})
	.await
}

/// Walks scripted verdicts for a callback, counting into `counters`.
///
/// Every callback carries a join's body, which the walk passes through unread.
async fn walked<Script>(
	receivers: &Receivers,
	callback: Callback,
	counters: &Counters,
	script: Script,
) -> Result<(), Refusal>
where
	Script: Fn(&Receiver) -> Verdict + Sync,
{
	let (user, _, room_id) = parties();
	let question = Question {
		callback,
		body: join_body(),
		user,
		room_id: Some(room_id),
		event_id: None,
		faults_admit: false,
	};

	walk(receivers, &question, counters, |_, receiver| ready(script(receiver))).await
}

fn receivers(ids: &[&str]) -> Receivers {
	ids.iter()
		.map(|&id| (id.into(), Receiver { base_url: id.to_owned(), ..receiver() }))
		.collect()
}
