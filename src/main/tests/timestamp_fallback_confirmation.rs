#![cfg(test)]

use std::{
	collections::BTreeMap,
	convert::identity,
	iter::once,
	net::TcpListener,
	sync::{
		Arc,
		atomic::{AtomicUsize, Ordering::SeqCst},
	},
	time::Duration,
};

use axum::{
	Json, Router,
	extract::State,
	http::{StatusCode, Uri},
	response::{IntoResponse, Response},
	routing::any,
};
use serde_json::{Value, from_str, json, value::RawValue as RawJsonValue};
use serde_urlencoded::from_str as from_query;
use tuwunel_core::{
	Result,
	result::NotFound,
	ruma::{
		CanonicalJsonObject, EventId, MilliSecondsSinceUnixEpoch, OwnedEventId, OwnedRoomId,
		OwnedServerName, RoomId, RoomVersionId, UInt, UserId,
		events::room::{member::MembershipState, message::RoomMessageEventContent},
	},
	utils::future::within,
};
use tuwunel_matrix::pdu::PduBuilder;
use tuwunel_service::{Services, users::NewDevice};

use self::{
	client::{Client, register},
	finish_stub::finish,
	fixture::boot,
	sign::sign,
	state_cache::membership_update,
	stub::{Stub, serve, server_name},
};

mod client;
mod fixture;

#[path = "fixture/finish_stub.rs"]
mod finish_stub;

#[path = "fixture/sign.rs"]
mod sign;

#[path = "fixture/state_cache.rs"]
mod state_cache;

#[path = "fixture/stub.rs"]
mod stub;

const EDGE_TS: u64 = 100;
const MISMATCH_TS: u64 = 120;
const CLIENT_MISMATCH_QUERY_TS: u64 = 10;
const ADMIN_MISMATCH_QUERY_TS: u64 = 20;
const DIRECTION_QUERY_TS: u64 = 50;
const CLIENT_OMISSION_QUERY_TS: u64 = 75;
const CLIENT_DECOY_TS: u64 = 80;
const ADMIN_MISDATED_QUERY_TS: u64 = 65;
const ADMIN_MISDATED_TS: u64 = 67;
const ADMIN_DECOY_TS: u64 = 70;
const REMOTE_QUERY_TS: u64 = 55;
const REMOTE_TS: u64 = 60;
const FAR_QUERY_TS: u64 = 40;
const FAR_TS: u64 = 45;
const NEAR_TS: u64 = 50;
const SINGLE_TS: u64 = 30;
const TIMEOUT: Duration = Duration::from_secs(20);

struct PeerState {
	origin: OwnedServerName,
	existing: OwnedEventId,
	existing_ts: u64,
	mismatch: OwnedEventId,
	client_missing: OwnedEventId,
	client_decoy: OwnedEventId,
	admin_decoy: OwnedEventId,
	remote: OwnedEventId,
	near: OwnedEventId,
	far: OwnedEventId,
	foreign: OwnedEventId,
	foreign_ts: u64,

	/// The event returned for every requested event ID.
	single: Box<RawJsonValue>,

	/// Backfill responses keyed by the event a request starts from.
	history: BTreeMap<OwnedEventId, Value>,
	timestamps: AtomicUsize,
	backfills: AtomicUsize,
}

enum Expected {
	NotFound,
	Local,
	ClientDecoy,
	AdminDecoy,
	Remote,
	Near,
}

struct Case<'a> {
	token: &'a str,
	path: &'a str,
	ts: u64,
	dir: &'a str,
	timestamps: usize,
	backfills: usize,
	label: &'a str,
	expected: Expected,
}

#[test]
fn timestamp_fallback_confirms_the_requested_event() -> Result {
	let peer_listener = TcpListener::bind(("127.0.0.1", 0))?;
	let peer = server_name(&peer_listener)?;

	let trusted = format!("federation.keys.trusted_servers=[\"{peer}\"]");

	let options = stub::OPTIONS.into_iter().chain([
		"federation.loopback=true",
		trusted.as_str(),
		"logging.filter=\"error\"",
	]);

	boot("timestamp-confirmation", options, async move |services, base| {
		exercise(services, base, peer, peer_listener).await
	})
}

async fn exercise(
	services: &Services,
	base: &str,
	peer: OwnedServerName,
	peer_listener: TcpListener,
) -> Result {
	let token = "timestamp-confirmation-token-000000000001";
	let admin_token = "timestamp-confirmation-admin-token-00000001";
	let user_id = register(services, "timestamp-confirmation", token).await?;

	let new_device = NewDevice {
		access_token: Some(admin_token),
		..Default::default()
	};

	services
		.users
		.create_device(&services.globals.server_user, new_device)
		.await?;

	let room_id = create_room(services, base, token).await?;
	let room_version = services.state.get_room_version(&room_id).await?;
	let (existing, pdu) =
		make_pdu(services, &user_id, &room_id, &room_version, EDGE_TS, "edge").await?;

	services
		.timeline
		.backfill_pdu(&room_id, services.globals.server_name(), pdu)
		.await?;

	let mismatch_ts = UInt::try_from(MISMATCH_TS).expect("test timestamp fits Matrix UInt");
	let mismatch_builder = PduBuilder {
		timestamp: Some(MilliSecondsSinceUnixEpoch(mismatch_ts)),
		..PduBuilder::timeline(&RoomMessageEventContent::text_plain("mismatch"))
	};

	let state_lock = services.state.mutex.lock(&room_id).await;
	let mismatch = services
		.timeline
		.build_and_append_pdu(mismatch_builder, &user_id, &room_id, &state_lock)
		.await?;

	drop(state_lock);

	let (client_decoy, client_decoy_pdu) =
		make_pdu(services, &user_id, &room_id, &room_version, CLIENT_DECOY_TS, "client decoy")
			.await?;

	let (admin_decoy, admin_decoy_pdu) =
		make_pdu(services, &user_id, &room_id, &room_version, ADMIN_DECOY_TS, "admin decoy")
			.await?;

	let (remote, remote_pdu) =
		make_pdu(services, &user_id, &room_id, &room_version, REMOTE_TS, "remote").await?;

	let (near, near_pdu) =
		make_pdu(services, &user_id, &room_id, &room_version, NEAR_TS, "near").await?;

	let (far, far_pdu) =
		make_pdu(services, &user_id, &room_id, &room_version, FAR_TS, "far").await?;

	let (single, single_pdu) =
		make_pdu(services, &user_id, &room_id, &room_version, SINGLE_TS, "single").await?;

	// A remote join holds the create event the same way: stored, outside the timeline.
	let outlier = from_str::<CanonicalJsonObject>(far_pdu.get())?
		.into_iter()
		.chain(once(("event_id".into(), far.as_str().into())))
		.collect();

	services.timeline.add_pdu_outlier(&far, &outlier);

	let history = [
		(&existing, json!([&client_decoy_pdu])),
		(&client_decoy, json!([&admin_decoy_pdu])),
		(&admin_decoy, json!([{}, &remote_pdu])),
		(&remote, json!([&near_pdu])),
		(&far, json!([&far_pdu])),
	]
	.map(|(event_id, pdus)| (event_id.clone(), pdus))
	.into();

	let foreign_room_id = create_room(services, base, token).await?;
	let foreign_ts = 8_000_000_000_000_u64
		.try_into()
		.expect("foreign timestamp fits Matrix UInt");

	let foreign_ts = MilliSecondsSinceUnixEpoch(foreign_ts);

	let foreign_builder = PduBuilder {
		timestamp: Some(foreign_ts),
		..PduBuilder::timeline(&RoomMessageEventContent::text_plain("foreign"))
	};

	let state_lock = services.state.mutex.lock(&foreign_room_id).await;
	let foreign = services
		.timeline
		.build_and_append_pdu(foreign_builder, &user_id, &foreign_room_id, &state_lock)
		.await?;

	drop(state_lock);

	let client_missing = format!("$timestamp-client-missing:{peer}").try_into()?;
	let counter = || AtomicUsize::new(0);
	let state = PeerState {
		origin: peer.clone(),
		existing,
		existing_ts: EDGE_TS,
		mismatch,
		client_missing,
		client_decoy,
		admin_decoy,
		remote,
		near,
		far,
		foreign,
		foreign_ts: u64::from(foreign_ts.0),
		single: single_pdu,
		history,
		timestamps: counter(),
		backfills: counter(),
	};

	let state = Arc::new(state);

	let stub = serve_peer(services, peer_listener, state.clone()).await?;

	let remote_user = UserId::parse_with_server_name("timestamp", &peer)?;

	services
		.state_cache
		.update_membership(membership_update(
			&room_id,
			&remote_user,
			MembershipState::Join,
			*services.globals.next_count(),
		))
		.await?;

	let exercise = async {
		exercise_routes(services, base, &room_id, token, admin_token, &state).await?;
		only_the_event_asked_for_is_placed(services, &room_id, &single).await
	};

	let outcome = within(TIMEOUT, exercise, "timestamp route exercise timed out")
		.await
		.and_then(identity);

	finish(stub, outcome)
}

async fn create_room(services: &Services, base: &str, token: &str) -> Result<OwnedRoomId> {
	Client { services, base, token }
		.create_room(&json!({}))
		.await
}

async fn make_pdu(
	services: &Services,
	user_id: &UserId,
	room_id: &RoomId,
	room_version: &RoomVersionId,
	ts: u64,
	body: &str,
) -> Result<(OwnedEventId, Box<RawJsonValue>)> {
	let ts = UInt::try_from(ts).expect("test timestamp fits Matrix UInt");
	let builder = PduBuilder {
		timestamp: Some(MilliSecondsSinceUnixEpoch(ts)),
		..PduBuilder::timeline(&RoomMessageEventContent::text_plain(body))
	};

	let (event, event_json) = sign(services, user_id, room_id, builder).await?;

	let pdu = services
		.federation
		.format_pdu_into(event_json, Some(room_version))
		.await;

	Ok((event.event_id, pdu))
}

async fn serve_peer(
	services: &Services,
	listener: TcpListener,
	state: Arc<PeerState>,
) -> Result<Stub> {
	let app = Router::new()
		.route("/_matrix/federation/{*rest}", any(answer_peer))
		.with_state(state);

	serve(services, listener, app).await
}

async fn answer_peer(uri: Uri, State(state): State<Arc<PeerState>>) -> Response {
	if uri.path().contains("/timestamp_to_event/") {
		let Some(query_ts) = query_value(&uri, "ts").and_then(|ts| ts.parse::<u64>().ok()) else {
			return (StatusCode::BAD_REQUEST, "timestamp query omitted ts").into_response();
		};

		let Some(dir) = query_value(&uri, "dir") else {
			return (StatusCode::BAD_REQUEST, "timestamp query omitted dir").into_response();
		};

		let expected_dir = if query_ts == DIRECTION_QUERY_TS { "b" } else { "f" };

		if dir != expected_dir {
			return (StatusCode::BAD_REQUEST, "timestamp query used an unexpected dir")
				.into_response();
		}

		state.timestamps.fetch_add(1, SeqCst);

		let event_id = match query_ts {
			| ts if ts == state.foreign_ts => &state.foreign,
			| CLIENT_MISMATCH_QUERY_TS | ADMIN_MISMATCH_QUERY_TS | DIRECTION_QUERY_TS =>
				&state.mismatch,
			| CLIENT_OMISSION_QUERY_TS => &state.client_missing,
			| ADMIN_MISDATED_QUERY_TS => &state.admin_decoy,
			| REMOTE_QUERY_TS => &state.remote,
			| FAR_QUERY_TS => &state.far,
			| _ =>
				return (StatusCode::BAD_REQUEST, "unexpected timestamp query").into_response(),
		};

		let origin_server_ts = match query_ts {
			| DIRECTION_QUERY_TS => MISMATCH_TS,
			| CLIENT_OMISSION_QUERY_TS => CLIENT_DECOY_TS,
			| ADMIN_MISDATED_QUERY_TS => ADMIN_MISDATED_TS,
			| REMOTE_QUERY_TS => REMOTE_TS,
			| FAR_QUERY_TS => FAR_TS,
			| _ => query_ts,
		};

		let payload = json!({
			"event_id": event_id,
			"origin_server_ts": origin_server_ts,
		});

		return Json(payload).into_response();
	}

	if uri.path().contains("/backfill/") {
		let Some(anchor) = query_value(&uri, "v") else {
			return (StatusCode::BAD_REQUEST, "backfill query omitted v").into_response();
		};

		state.backfills.fetch_add(1, SeqCst);

		let Some(pdus) = <&EventId>::try_from(anchor.as_str())
			.ok()
			.and_then(|anchor| state.history.get(anchor))
		else {
			return (StatusCode::BAD_REQUEST, "backfill query used an unexpected anchor")
				.into_response();
		};

		return carrying(&state, pdus);
	}

	if uri.path().contains("/event/") {
		return carrying(&state, &json!([&state.single]));
	}

	(StatusCode::NOT_FOUND, "unexpected federation request").into_response()
}

fn carrying(state: &PeerState, pdus: &Value) -> Response {
	let payload = json!({
		"origin": state.origin.as_str(),
		"origin_server_ts": 0,
		"pdus": pdus,
	});

	Json(payload).into_response()
}

fn query_value(uri: &Uri, name: &str) -> Option<String> {
	from_query::<Vec<(String, String)>>(uri.query()?)
		.ok()?
		.into_iter()
		.find_map(|(key, value)| (key == name).then_some(value))
}

async fn exercise_routes(
	services: &Services,
	base: &str,
	room_id: &RoomId,
	token: &str,
	admin_token: &str,
	peer: &PeerState,
) -> Result {
	let client_path = format!("/_matrix/client/v1/rooms/{room_id}/timestamp_to_event");
	let admin_path = format!("/_synapse/admin/v1/rooms/{room_id}/timestamp_to_event");

	assert_case(services, base, peer, Case {
		token,
		path: &client_path,
		ts: CLIENT_MISMATCH_QUERY_TS,
		dir: "f",
		timestamps: 1,
		backfills: 0,
		label: "client mismatch preserves local",
		expected: Expected::Local,
	})
	.await?;

	assert_case(services, base, peer, Case {
		token: admin_token,
		path: &admin_path,
		ts: ADMIN_MISMATCH_QUERY_TS,
		dir: "f",
		timestamps: 2,
		backfills: 0,
		label: "admin mismatch preserves local",
		expected: Expected::Local,
	})
	.await?;

	assert_case(services, base, peer, Case {
		token,
		path: &client_path,
		ts: DIRECTION_QUERY_TS,
		dir: "b",
		timestamps: 3,
		backfills: 0,
		label: "client direction mismatch",
		expected: Expected::NotFound,
	})
	.await?;

	assert_case(services, base, peer, Case {
		token,
		path: &client_path,
		ts: CLIENT_OMISSION_QUERY_TS,
		dir: "f",
		timestamps: 4,
		backfills: 1,
		label: "client omission answers from the round",
		expected: Expected::ClientDecoy,
	})
	.await?;

	assert_case(services, base, peer, Case {
		token: admin_token,
		path: &admin_path,
		ts: ADMIN_MISDATED_QUERY_TS,
		dir: "f",
		timestamps: 5,
		backfills: 2,
		label: "admin misdated claim answers the stored timestamp",
		expected: Expected::AdminDecoy,
	})
	.await?;

	assert_case(services, base, peer, Case {
		token: admin_token,
		path: &admin_path,
		ts: peer.foreign_ts,
		dir: "f",
		timestamps: 6,
		backfills: 2,
		label: "admin cross-room target",
		expected: Expected::NotFound,
	})
	.await?;

	assert_case(services, base, peer, Case {
		token,
		path: &client_path,
		ts: REMOTE_QUERY_TS,
		dir: "f",
		timestamps: 7,
		backfills: 3,
		label: "client confirmed remote target",
		expected: Expected::Remote,
	})
	.await?;

	assert_case(services, base, peer, Case {
		token,
		path: &client_path,
		ts: FAR_QUERY_TS,
		dir: "f",
		timestamps: 8,
		backfills: 4,
		label: "a target past one round answers the nearest event held",
		expected: Expected::Near,
	})
	.await?;

	let far = services
		.timeline
		.get_pdu_count(&peer.far)
		.await
		.present()?;

	assert!(far.is_none(), "the far target was placed apart from the history held");

	Ok(())
}

/// An event sent in answer to a request for another one is not placed.
///
/// The same event is placed when it is the one asked for.
#[tracing::instrument(level = "debug", skip_all)]
async fn only_the_event_asked_for_is_placed(
	services: &Services,
	room_id: &RoomId,
	single: &EventId,
) -> Result {
	let wanted = <&EventId>::try_from("$timestamp-another-event")?;
	let refused = services
		.timeline
		.fetch_remote_event(room_id, wanted)
		.await
		.expect_err("another event was taken")
		.to_string();

	let placed = services.timeline.get_pdu_id(single).await;

	assert!(refused.contains("was sent for"), "{refused}");
	assert!(placed.is_missing(), "it was placed: {placed:?}");

	services
		.timeline
		.fetch_remote_event(room_id, single)
		.await?;

	services.timeline.get_pdu_id(single).await?;

	Ok(())
}

async fn assert_case(
	services: &Services,
	base: &str,
	peer: &PeerState,
	case: Case<'_>,
) -> Result {
	let (status, body) =
		timestamp(services, base, case.token, case.path, case.ts, case.dir).await?;

	match case.expected {
		| Expected::NotFound => assert_not_found(status, &body, case.label),
		| Expected::Local =>
			assert_hit(status, &body, &peer.existing, peer.existing_ts, case.label),
		| Expected::ClientDecoy =>
			assert_hit(status, &body, &peer.client_decoy, CLIENT_DECOY_TS, case.label),
		| Expected::AdminDecoy =>
			assert_hit(status, &body, &peer.admin_decoy, ADMIN_DECOY_TS, case.label),
		| Expected::Remote => assert_hit(status, &body, &peer.remote, REMOTE_TS, case.label),
		| Expected::Near => assert_hit(status, &body, &peer.near, NEAR_TS, case.label),
	}

	assert_eq!(peer.timestamps.load(SeqCst), case.timestamps, "{}", case.label);
	assert_eq!(peer.backfills.load(SeqCst), case.backfills, "{}", case.label);

	Ok(())
}

async fn timestamp(
	services: &Services,
	base: &str,
	token: &str,
	path: &str,
	ts: u64,
	dir: &str,
) -> Result<(u16, Value)> {
	let response = services
		.client
		.clients
		.default
		.get(format!("{base}{path}?ts={ts}&dir={dir}"))
		.bearer_auth(token)
		.send()
		.await?;

	let status = response.status().as_u16();
	let body = response.json().await?;

	Ok((status, body))
}

fn assert_not_found(status: u16, body: &Value, label: &str) {
	assert_eq!(status, 404, "{label}: {body}");
	assert_eq!(body["errcode"], "M_NOT_FOUND", "{label}: {body}");
}

fn assert_hit(status: u16, body: &Value, event_id: &OwnedEventId, ts: u64, label: &str) {
	assert_eq!(status, StatusCode::OK.as_u16(), "{label}");
	assert_eq!(body.get("event_id").and_then(Value::as_str), Some(event_id.as_str()), "{label}");
	assert_eq!(
		body.get("origin_server_ts")
			.and_then(Value::as_u64),
		Some(ts),
		"{label}"
	);
}
