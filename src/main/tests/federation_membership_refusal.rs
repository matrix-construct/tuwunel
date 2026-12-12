#![cfg(test)]

use std::{
	fs::remove_dir_all,
	net::TcpListener,
	path::PathBuf,
	sync::{Arc, Mutex},
	time::Duration,
};

use futures::future::join;
use reqwest::StatusCode;
use serde_json::{
	Value, json,
	value::{RawValue as RawJsonValue, to_raw_value},
};
use tokio::time::{sleep, timeout};
use tuwunel::{Args, Runtime, Server, async_run, async_start, async_stop};
use tuwunel_core::{
	Result,
	debug::logging,
	err,
	log::{Capture, Level, capture::Data},
	ruma::{
		CanonicalJsonObject, CanonicalJsonValue, OwnedEventId, OwnedRoomId, OwnedUserId, RoomId,
		RoomVersionId, UserId,
		api::federation::membership::{
			create_join_event::v2::Request as JoinRequest,
			create_knock_event::v1::Request as KnockRequest,
			create_leave_event::v2::Request as LeaveRequest,
		},
		events::{
			StateEventContent,
			room::{
				join_rules::{JoinRule, RoomJoinRulesEventContent},
				member::MembershipState,
				server_acl::RoomServerAclEventContent,
			},
		},
	},
};
use tuwunel_matrix::{event::gen_event_id, pdu::PduBuilder};
use tuwunel_service::{
	Services,
	membership::Join,
	users::{NewDevice, Register},
};

use self::{
	federation::submit,
	membership_pdu::{Prepared, prepare},
	timeline::timelined,
};

mod federation;

#[path = "federation/membership_pdu.rs"]
mod membership_pdu;

#[path = "fixture/sign.rs"]
mod sign;

#[path = "fixture/timeline.rs"]
mod timeline;

const DENIED_ORIGIN: &str = "denied-origin.invalid";

struct DatabasePath(PathBuf);

#[derive(Clone, Copy, Debug)]
enum Route {
	Join,
	Leave,
	Knock,
}

impl Drop for DatabasePath {
	fn drop(&mut self) { remove_dir_all(&self.0).ok(); }
}

#[test]
fn membership_nonacceptance_is_forbidden() -> Result {
	let listener = TcpListener::bind(("127.0.0.1", 0))?;
	let port = listener.local_addr()?.port();
	let db_path = DatabasePath(Args::test_database_path("membership-refusal"));

	let mut args = Args::default_test(&["fresh", "cleanup"])
		.with_database_path(&db_path.0)
		.with_loopback_listener(port);

	args.option.extend(["listening=true".to_owned()]);

	let runtime = Runtime::new(Some(&args))?;
	let server = Server::new(Some(&args), Some(&runtime))?;
	let result = runtime.block_on(async {
		let services = async_start(&server).await?;
		let base = format!("http://127.0.0.1:{port}");

		drop(listener);

		let exercise = async {
			let outcome = exercise(&services, &base).await;
			let shutdown = server.server.shutdown();

			outcome.and(shutdown)
		};

		let (run_result, outcome) = join(async_run(&server), exercise).await;

		drop(services);
		async_stop(&server).await?;
		run_result?;

		outcome
	});

	drop(runtime);
	result
}

async fn exercise(services: &Services, base: &str) -> Result {
	wait_until_ready(services, base).await?;

	let admin = register(services, "membership-admin").await?;
	let token = "membership-refusal-regression-token";

	let new_device = NewDevice {
		access_token: Some(token),
		..Default::default()
	};

	services
		.users
		.create_device(&admin, new_device)
		.await?;

	let room_id = create_room(services, base, token).await?;

	let joining = register(services, "joining-refusal").await?;
	let join_event = prepare(services, &joining, &room_id, MembershipState::Join).await?;

	assert_malformed(services, base, Route::Join, &room_id, &join_event).await?;
	ban(services, &admin, &joining, &room_id).await?;
	assert_refused(services, base, Route::Join, &room_id, &join_event).await?;

	let leaving = register(services, "leaving-refusal").await?;

	join_room(services, &leaving, &room_id).await?;
	let leave_event = prepare(services, &leaving, &room_id, MembershipState::Leave).await?;

	assert_invalid_leave_is_logged(services, base, &room_id, &leave_event).await?;
	assert_malformed(services, base, Route::Leave, &room_id, &leave_event).await?;
	ban(services, &admin, &leaving, &room_id).await?;
	assert_refused(services, base, Route::Leave, &room_id, &leave_event).await?;

	set_knock_rule(services, &admin, &room_id).await?;

	let knocking = register(services, "knocking-refusal").await?;
	let knock_event = prepare(services, &knocking, &room_id, MembershipState::Knock).await?;

	assert_malformed(services, base, Route::Knock, &room_id, &knock_event).await?;
	ban(services, &admin, &knocking, &room_id).await?;
	assert_refused(services, base, Route::Knock, &room_id, &knock_event).await?;

	let replay_room = create_room(services, base, token).await?;
	let replaying = register(services, "replaying-refusal").await?;

	assert_replay_needs_membership(services, base, &admin, &replay_room, &replaying).await?;

	let disabled_room = create_room(services, base, token).await?;
	let outsider = register(services, "joining-disabled").await?;
	let outsider_join =
		prepare(services, &outsider, &disabled_room, MembershipState::Join).await?;

	services.metadata.disable_room(&disabled_room);
	assert_disabled(services, base, &disabled_room, &outsider_join).await?;

	let origin_room = create_room(services, base, token).await?;

	assert_origin_authenticated(services, base, &admin, &origin_room).await
}

async fn wait_until_ready(services: &Services, base: &str) -> Result {
	let url = format!("{base}/_matrix/client/versions");

	timeout(Duration::from_secs(10), async {
		loop {
			if services
				.client
				.clients
				.default
				.get(&url)
				.send()
				.await
				.is_ok()
			{
				break;
			}

			sleep(Duration::from_millis(20)).await;
		}
	})
	.await
	.map_err(|_| err!("server listener did not become ready"))?;

	Ok(())
}

async fn register(services: &Services, localpart: &str) -> Result<OwnedUserId> {
	let user_id = UserId::parse_with_server_name(localpart, services.globals.server_name())?;

	services
		.users
		.full_register(Register {
			user_id: Some(&user_id),
			password: Some("membership-refusal-password"),
			..Default::default()
		})
		.await?;

	Ok(user_id)
}

async fn create_room(services: &Services, base: &str, token: &str) -> Result<OwnedRoomId> {
	let response = services
		.client
		.clients
		.default
		.post(format!("{base}/_matrix/client/v3/createRoom"))
		.bearer_auth(token)
		.json(&json!({ "preset": "public_chat" }))
		.send()
		.await?
		.error_for_status()?
		.json::<Value>()
		.await?;

	let room_id = response
		.get("room_id")
		.and_then(Value::as_str)
		.ok_or_else(|| err!("createRoom response omitted room_id"))?;

	Ok(room_id.try_into()?)
}

async fn join_room(services: &Services, user_id: &UserId, room_id: &RoomId) -> Result {
	services
		.membership
		.join(Join {
			sender_user: user_id,
			room_id,
			orig_room_id: None,
			reason: None,
			servers: &[],
			is_appservice: false,
			extra_content: None,
		})
		.await
}

async fn ban(services: &Services, admin: &UserId, user_id: &UserId, room_id: &RoomId) -> Result {
	let state_lock = services.state.mutex.lock(room_id).await;

	services
		.membership
		.ban(room_id, user_id, None, admin, &state_lock)
		.await
}

async fn set_knock_rule(services: &Services, admin: &UserId, room_id: &RoomId) -> Result {
	let content = RoomJoinRulesEventContent::new(JoinRule::Knock);

	append_state(services, admin, room_id, &content).await
}

async fn append_state<Content>(
	services: &Services,
	admin: &UserId,
	room_id: &RoomId,
	content: &Content,
) -> Result
where
	Content: StateEventContent + Sync,
{
	let builder = PduBuilder::state(String::new(), content);
	let state_lock = services.state.mutex.lock(room_id).await;

	services
		.timeline
		.build_and_append_pdu(builder, admin, room_id, &state_lock)
		.await
		.map(drop)
}

async fn assert_malformed(
	services: &Services,
	base: &str,
	route: Route,
	room_id: &RoomId,
	event: &Prepared,
) -> Result {
	let mut pdu: Value = serde_json::from_str(event.pdu.get())?;

	pdu["type"] = json!("m.room.topic");

	let response = route
		.send(services, base, room_id, &event.event_id, to_raw_value(&pdu)?)
		.await?;

	assert_eq!(response.0, 400, "{route:?}: {}", response.1);

	Ok(())
}

async fn assert_refused(
	services: &Services,
	base: &str,
	route: Route,
	room_id: &RoomId,
	event: &Prepared,
) -> Result {
	forbidden(services, base, route, room_id, event).await?;

	assert!(
		services
			.pdu_metadata
			.is_event_soft_failed(&event.event_id)
			.await?,
		"{route:?}: missing soft-fail marker",
	);

	assert!(
		!timelined(services, &event.event_id).await?,
		"{route:?}: refused event entered the timeline",
	);

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn assert_invalid_leave_is_logged(
	services: &Services,
	base: &str,
	room_id: &RoomId,
	event: &Prepared,
) -> Result {
	// Removing the type keeps the body valid JSON and makes event ID derivation fail.
	let mut pdu: Value = serde_json::from_str(event.pdu.get())?;

	pdu.as_object_mut()
		.expect("leave event is an object")
		.remove("type");

	// The server may log from another thread while this test awaits the response.
	let recorded = Arc::new(Mutex::new(None));
	let sink = recorded.clone();
	let capture = Capture::new(
		&services.server.log.capture,
		Some(|data: Data<'_>| data.level() == Level::WARN),
		move |data: Data<'_>| {
			if data.message() == "Could not read the remote leave event" {
				*sink.lock().expect("log capture lock") = Some(data.values.to_vec());
			}
		},
	);

	let guard = capture.start();
	let (status, response) = Route::Leave
		.send(services, base, room_id, &event.event_id, to_raw_value(&pdu)?)
		.await?;

	drop(guard);

	assert_eq!(status, 400, "{response}");
	assert_eq!(response["errcode"], "M_BAD_JSON", "{response}");
	assert_eq!(response["error"], "M_BAD_JSON: Could not convert event to canonical json.");

	let fields = recorded.lock().expect("log capture lock");

	// `debug_warn!` compiles out of builds without extra debug logging.
	assert_eq!(fields.is_some(), logging(), "{fields:?}");

	let Some(fields) = fields.as_ref() else {
		return Ok(());
	};

	let field = |key| {
		fields
			.iter()
			.find(|(name, _)| *name == key)
			.map(|(_, v)| v.as_str())
	};

	assert_eq!(field("origin"), Some(services.globals.server_name().as_str()));
	assert_eq!(field("room_id"), Some(room_id.as_str()));
	assert_eq!(field("requested_event_id"), Some(event.event_id.as_str()));
	assert!(field("error").is_some_and(|error| error.contains("type")), "{fields:?}");

	Ok(())
}

/// A join replayed through `send_join` returns state only while its user is
/// joined.
///
/// The replay finds the join already accepted, so the user's membership now,
/// not the stored event, decides whether the room's state goes back.
async fn assert_replay_needs_membership(
	services: &Services,
	base: &str,
	admin: &UserId,
	room_id: &RoomId,
	user_id: &UserId,
) -> Result {
	let join_event = accepted(services, base, Route::Join, room_id, user_id).await?;
	let replay =
		answered(services, base, Route::Join, room_id, &join_event, StatusCode::OK).await?;

	assert!(
		replay["state"]
			.as_array()
			.is_some_and(|state| !state.is_empty()),
		"{replay}"
	);

	accepted(services, base, Route::Leave, room_id, user_id).await?;
	assert_replay_refused(services, base, room_id, &join_event).await?;

	accepted(services, base, Route::Join, room_id, user_id).await?;
	answered(services, base, Route::Join, room_id, &join_event, StatusCode::OK).await?;

	accepted(services, base, Route::Leave, room_id, user_id).await?;
	services
		.membership
		.invite(admin, user_id, room_id, None, false)
		.await?;

	assert_replay_refused(services, base, room_id, &join_event).await?;

	accepted(services, base, Route::Leave, room_id, user_id).await?;
	set_knock_rule(services, admin, room_id).await?;
	accepted(services, base, Route::Knock, room_id, user_id).await?;
	assert_replay_refused(services, base, room_id, &join_event).await?;

	ban(services, admin, user_id, room_id).await?;
	assert_replay_refused(services, base, room_id, &join_event).await
}

async fn accepted(
	services: &Services,
	base: &str,
	route: Route,
	room_id: &RoomId,
	user_id: &UserId,
) -> Result<Prepared> {
	let event = prepare(services, user_id, room_id, route.membership()).await?;

	answered(services, base, route, room_id, &event, StatusCode::OK).await?;

	Ok(event)
}

async fn assert_replay_refused(
	services: &Services,
	base: &str,
	room_id: &RoomId,
	join_event: &Prepared,
) -> Result {
	let refusal = forbidden(services, base, Route::Join, room_id, join_event).await?;

	assert!(
		refusal["error"]
			.as_str()
			.is_some_and(|error| error.contains("no longer joined")),
		"{refusal}"
	);

	assert!(refusal["state"].is_null(), "{refusal}");

	Ok(())
}

/// A join into a room whose federation this server disabled is refused.
///
/// The event names this server as its origin, as a peer's copy of this
/// server's join template does, and the receive path still refuses it.
async fn assert_disabled(
	services: &Services,
	base: &str,
	room_id: &RoomId,
	event: &Prepared,
) -> Result {
	let pdu: Value = serde_json::from_str(event.pdu.get())?;
	let body = forbidden(services, base, Route::Join, room_id, event).await?;

	assert_eq!(pdu["origin"], services.globals.server_name().as_str(), "{pdu}");
	assert!(
		body["error"]
			.as_str()
			.is_some_and(|error| error.contains("disabled")),
		"{body}"
	);

	assert!(
		!timelined(services, &event.event_id).await?,
		"refused join entered the timeline"
	);

	Ok(())
}

/// A membership event is judged by the server that sent it, not by the
/// `origin` its JSON names.
///
/// The join and knock routes accept an event whose JSON omits `origin` or
/// names a server the room's ACL denies. They refuse one whose `origin` names
/// no server, `null` included, as bad JSON.
async fn assert_origin_authenticated(
	services: &Services,
	base: &str,
	admin: &UserId,
	room_id: &RoomId,
) -> Result {
	let allow = vec!["*".to_owned()];
	let deny = vec![DENIED_ORIGIN.to_owned()];
	let allow_ip_literals = false;
	let acl = RoomServerAclEventContent::new(allow_ip_literals, allow, deny);

	append_state(services, admin, room_id, &acl).await?;
	assert_origin_cases(services, base, Route::Join, room_id).await?;
	set_knock_rule(services, admin, room_id).await?;
	assert_origin_cases(services, base, Route::Knock, room_id).await
}

/// Runs the route's four `origin` cases, each from a new user.
///
/// The user's localpart names the case and the membership, so the cases of
/// both routes can share one room.
async fn assert_origin_cases(
	services: &Services,
	base: &str,
	route: Route,
	room_id: &RoomId,
) -> Result {
	let membership = route.membership();
	let name = membership.as_str();
	let denied = Some(DENIED_ORIGIN);
	let null = CanonicalJsonValue::Null;
	let malformed = CanonicalJsonValue::String("not a server name".into());

	accepted_from(services, base, route, room_id, &format!("absent-{name}"), None).await?;
	accepted_from(services, base, route, room_id, &format!("denied-{name}"), denied).await?;
	refused_from(services, base, route, room_id, &format!("null-{name}"), null).await?;
	refused_from(services, base, route, room_id, &format!("malformed-{name}"), malformed).await
}

/// Submits a new local user's event with its `origin` replaced, and asserts
/// the route accepted it into the timeline.
///
/// The timeline is checked as well as the status, so a success answered for
/// an event that was never appended still fails.
async fn accepted_from(
	services: &Services,
	base: &str,
	route: Route,
	room_id: &RoomId,
	localpart: &str,
	origin: Option<&str>,
) -> Result {
	let replacement = origin.map(|origin| CanonicalJsonValue::String(origin.into()));
	let event = submission(services, route, room_id, localpart, replacement).await?;

	answered(services, base, route, room_id, &event, StatusCode::OK).await?;

	assert!(
		timelined(services, &event.event_id).await?,
		"{route:?} naming origin {origin:?} did not enter the timeline",
	);

	Ok(())
}

/// Submits a new local user's event whose `origin` names no server, and
/// asserts the route refused it as bad JSON.
///
/// The event must also stay out of the timeline, so a refusal answered after
/// the event was appended still fails.
async fn refused_from(
	services: &Services,
	base: &str,
	route: Route,
	room_id: &RoomId,
	localpart: &str,
	origin: CanonicalJsonValue,
) -> Result {
	let event = submission(services, route, room_id, localpart, Some(origin)).await?;
	let body = answered(services, base, route, room_id, &event, StatusCode::BAD_REQUEST).await?;

	assert_eq!(body["errcode"], "M_BAD_JSON", "{route:?}: {body}");
	assert!(
		!timelined(services, &event.event_id).await?,
		"{route:?}: refused event entered the timeline",
	);

	Ok(())
}

/// Registers a new local user and builds its membership event with `origin`
/// replaced, or removed for `None`.
///
/// Each case registers its own user, since an accepted membership changes
/// which events that user may submit next.
async fn submission(
	services: &Services,
	route: Route,
	room_id: &RoomId,
	localpart: &str,
	origin: Option<CanonicalJsonValue>,
) -> Result<Prepared> {
	let user_id = register(services, localpart).await?;
	let event = prepare(services, &user_id, room_id, route.membership()).await?;

	with_origin(services, room_id, &event, origin).await
}

/// Rebuilds the event with `origin` set to the given value, or removed.
///
/// The content hash, signature and event ID are computed again after the
/// change, so the route receives a validly signed event.
async fn with_origin(
	services: &Services,
	room_id: &RoomId,
	event: &Prepared,
	origin: Option<CanonicalJsonValue>,
) -> Result<Prepared> {
	let room_version = services.state.get_room_version(room_id).await?;
	let pdu: CanonicalJsonObject = serde_json::from_str(event.pdu.get())?;
	let pdu = resigned(services, pdu, origin, &room_version)?;
	let event_id = gen_event_id(&pdu, &room_version)?;
	let pdu = to_raw_value(&pdu)?;

	Ok(Prepared { event_id, pdu })
}

fn resigned(
	services: &Services,
	mut pdu: CanonicalJsonObject,
	origin: Option<CanonicalJsonValue>,
	room_version: &RoomVersionId,
) -> Result<CanonicalJsonObject> {
	match origin {
		| Some(origin) => pdu.insert("origin".into(), origin),
		| None => pdu.remove("origin"),
	};

	services
		.server_keys
		.hash_and_sign_event(&mut pdu, room_version)?;

	Ok(pdu)
}

/// Submits the event through the route and asserts a 403 `M_FORBIDDEN`.
///
/// The body comes back for the caller to inspect further.
async fn forbidden(
	services: &Services,
	base: &str,
	route: Route,
	room_id: &RoomId,
	event: &Prepared,
) -> Result<Value> {
	let body = answered(services, base, route, room_id, event, StatusCode::FORBIDDEN).await?;

	assert_eq!(body["errcode"], "M_FORBIDDEN", "{route:?}: {body}");

	Ok(body)
}

async fn answered(
	services: &Services,
	base: &str,
	route: Route,
	room_id: &RoomId,
	event: &Prepared,
	expected: StatusCode,
) -> Result<Value> {
	let (status, body) = route
		.send(services, base, room_id, &event.event_id, event.pdu.clone())
		.await?;

	assert_eq!(status, expected.as_u16(), "{route:?}: {body}");

	Ok(body)
}

impl Route {
	async fn send(
		self,
		services: &Services,
		base: &str,
		room_id: &RoomId,
		event_id: &OwnedEventId,
		pdu: Box<RawJsonValue>,
	) -> Result<(u16, Value)> {
		let (status, body) = match self {
			| Self::Join =>
				submit(services, base, JoinRequest::new, room_id, event_id, pdu).await,
			| Self::Leave =>
				submit(services, base, LeaveRequest::new, room_id, event_id, pdu).await,
			| Self::Knock =>
				submit(services, base, KnockRequest::new, room_id, event_id, pdu).await,
		}?;

		Ok((status, serde_json::from_str(&body)?))
	}

	fn membership(self) -> MembershipState {
		match self {
			| Self::Join => MembershipState::Join,
			| Self::Leave => MembershipState::Leave,
			| Self::Knock => MembershipState::Knock,
		}
	}
}
