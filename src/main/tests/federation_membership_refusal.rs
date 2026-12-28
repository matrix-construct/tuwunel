#![cfg(test)]

use std::sync::{Arc, Mutex};

use reqwest::StatusCode;
use serde_json::{
	Value, json,
	value::{RawValue as RawJsonValue, to_raw_value},
};
use tuwunel_core::{
	Result,
	debug::logging,
	itertools::Itertools,
	log::{Capture, Level, capture::Data},
	ruma::{
		CanonicalJsonObject, CanonicalJsonValue, OwnedEventId, OwnedRoomId, RoomId,
		RoomVersionId, UserId,
		api::federation::membership::{
			create_join_event::v2::Request as JoinRequest,
			create_knock_event::v1::Request as KnockRequest,
			create_leave_event::v2::Request as LeaveRequest,
			prepare_join_event::v1::Request as MakeJoinRequest,
			prepare_knock_event::v1::Request as MakeKnockRequest,
			prepare_leave_event::v1::Request as MakeLeaveRequest,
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
use tuwunel_service::{Services, membership::Join};

use self::{
	client::{Client, PASSWORD, register, register_account},
	federation::{send, submit},
	fixture::boot,
	membership_pdu::{Prepared, prepare},
	timeline::timelined,
};

mod client;
mod federation;
mod fixture;

#[path = "federation/membership_pdu.rs"]
mod membership_pdu;

#[path = "fixture/sign.rs"]
mod sign;

#[path = "fixture/timeline.rs"]
mod timeline;

const DENIED_ORIGIN: &str = "denied-origin.invalid";

#[derive(Clone, Copy, Debug)]
enum Route {
	Join,
	Leave,
	Knock,
}

#[test]
fn membership_nonacceptance_is_forbidden() -> Result { boot("membership-refusal", [], exercise) }

async fn exercise(services: &Services, base: &str) -> Result {
	let token = "membership-refusal-regression-token";
	let admin = register(services, "membership-admin", token).await?;

	let room_id = create_room(services, base, token).await?;

	let joining = register_account(services, "joining-refusal", PASSWORD).await?;
	let join_event = prepare(services, &joining, &room_id, MembershipState::Join).await?;

	assert_malformed(services, base, Route::Join, &room_id, &join_event).await?;
	ban(services, &admin, &joining, &room_id).await?;
	assert_refused(services, base, Route::Join, &room_id, &join_event).await?;

	let leaving = register_account(services, "leaving-refusal", PASSWORD).await?;

	join_room(services, &leaving, &room_id).await?;
	let leave_event = prepare(services, &leaving, &room_id, MembershipState::Leave).await?;

	assert_invalid_leave_is_logged(services, base, &room_id, &leave_event).await?;
	assert_malformed(services, base, Route::Leave, &room_id, &leave_event).await?;
	ban(services, &admin, &leaving, &room_id).await?;
	assert_refused(services, base, Route::Leave, &room_id, &leave_event).await?;

	set_knock_rule(services, &admin, &room_id).await?;

	let knocking = register_account(services, "knocking-refusal", PASSWORD).await?;
	let knock_event = prepare(services, &knocking, &room_id, MembershipState::Knock).await?;

	assert_malformed(services, base, Route::Knock, &room_id, &knock_event).await?;
	ban(services, &admin, &knocking, &room_id).await?;
	assert_refused(services, base, Route::Knock, &room_id, &knock_event).await?;

	let replay_room = create_room(services, base, token).await?;
	let replaying = register_account(services, "replaying-refusal", PASSWORD).await?;

	assert_replay_needs_membership(services, base, &admin, &replay_room, &replaying).await?;

	let retried_room = create_room(services, base, token).await?;

	assert_replay_answers_the_stored_join(services, base, &admin, &retried_room).await?;

	let disabled_room = create_room(services, base, token).await?;
	let outsider = register_account(services, "joining-disabled", PASSWORD).await?;
	let outsider_join =
		prepare(services, &outsider, &disabled_room, MembershipState::Join).await?;

	services.metadata.disable_room(&disabled_room);
	assert_disabled(services, base, &disabled_room, &outsider_join).await?;

	let origin_room = create_room(services, base, token).await?;

	assert_origin_authenticated(services, base, &admin, &origin_room).await?;

	let closed_room = create_room(services, base, token).await?;

	assert_closed_room(services, base, &admin, &closed_room).await?;

	let template_room = create_room(services, base, token).await?;

	assert_templates_unsigned(services, base, &admin, &template_room).await
}

async fn create_room(services: &Services, base: &str, token: &str) -> Result<OwnedRoomId> {
	Client { services, base, token }
		.create_room(&json!({ "preset": "public_chat" }))
		.await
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

/// Refuses a signed event with one field that does not fit the route.
///
/// Each case changes one field and signs the event again, so only the check of
/// that field can refuse it, and the answer names the fault.
#[tracing::instrument(level = "debug", skip_all)]
async fn assert_malformed(
	services: &Services,
	base: &str,
	route: Route,
	room_id: &RoomId,
	event: &Prepared,
) -> Result {
	let text = |value: &str| Some(CanonicalJsonValue::String(value.into()));
	let ban = CanonicalJsonObject::from([("membership".into(), "ban".to_owned().into())]);
	let cases = [
		("room_id", text("!another:localhost"), "for another room"),
		("type", text("m.room.topic"), "type"),
		("content", Some(ban.into()), "membership"),
		("sender", text("@someone:elsewhere.example"), "server"),
		("state_key", text("@someone:localhost"), "state_key"),
		("state_key", text("nobody"), "readable"),
		("sender", None, "sender"),
	];

	let mut answers = Vec::new();

	for (key, value, fault) in cases {
		let altered = with_field(services, room_id, event, key, value.clone()).await?;
		let (status, body) = route
			.send(services, base, room_id, &altered.event_id, altered.pdu)
			.await?;

		let named = body["error"]
			.as_str()
			.is_some_and(|error| error.contains(fault));

		answers.push((key, value.is_some(), status, body["errcode"].clone(), named, body));
	}

	let refused = |(_, _, status, errcode, named, _): &(_, _, u16, Value, bool, Value)| {
		*status == 400 && errcode == "M_INVALID_PARAM" && *named
	};

	assert!(answers.iter().all(refused), "{route:?}: {answers:#?}");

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

/// A join replayed through `send_join` is answered from the stored join and the
/// state before it.
///
/// Before the replay the room's state moves on, and the replayed copy gains a
/// key its event ID does not cover, so an answer built from either one differs.
/// A join without a recorded state is answered with the room's present state,
/// and one stored without this server's signature gains it.
#[tracing::instrument(level = "debug", skip_all)]
async fn assert_replay_answers_the_stored_join(
	services: &Services,
	base: &str,
	admin: &UserId,
	room_id: &RoomId,
) -> Result {
	let user_id = register_account(services, "retried-join", PASSWORD).await?;
	let join_event = prepare(services, &user_id, room_id, MembershipState::Join).await?;
	let retry = with_displayname(&join_event)?;
	let first =
		answered(services, base, Route::Join, room_id, &join_event, StatusCode::OK).await?;

	set_knock_rule(services, admin, room_id).await?;

	let stored = &first["event"];
	let state = events(&first["state"]);
	let replay = replayed(services, base, room_id, &retry, stored).await?;

	assert!(!state.is_empty(), "{first}");
	assert_eq!(events(&replay["state"]), state, "not the state before the join");

	let cites_join_rule = events(&replay["auth_chain"])
		.iter()
		.any(|event| event.contains("m.room.join_rules"));

	assert!(cites_join_rule, "the chain lacks the join rule the join cites: {replay}");

	let shorteventid = services
		.short
		.get_shorteventid(&join_event.event_id)
		.await?;

	services.db["shorteventid_shortstatehash"].remove(&shorteventid.to_be_bytes());

	let replay = replayed(services, base, room_id, &retry, stored).await?;

	assert_ne!(events(&replay["state"]), state, "the join still has a recorded state");

	let pdu_id = services
		.timeline
		.get_pdu_id(&join_event.event_id)
		.await?;

	let pdu = services
		.timeline
		.get_pdu_json_from_id(&pdu_id)
		.await?;

	let elsewhere = serde_json::to_vec(&redacted_elsewhere(pdu))?;

	services.db["pduid_pdu"].insert(&pdu_id, elsewhere);

	let replay = answered(services, base, Route::Join, room_id, &retry, StatusCode::OK).await?;
	let ours = services.globals.server_name().as_str();
	let signature = &stored["signatures"][ours];

	for key in ["content", "hashes"] {
		assert_eq!(replay["event"][key], stored[key], "{key} of another event: {replay}");
	}

	assert!(signature.is_object(), "{first}");
	assert_eq!(
		&replay["event"]["signatures"][ours], signature,
		"not our signature of the stored join: {replay}"
	);

	Ok(())
}

/// Adds a display name to a join, leaving its hashes, signatures and ID as
/// they were.
///
/// The ID covers the redacted event, and redaction drops the name.
fn with_displayname(event: &Prepared) -> Result<Prepared> {
	let mut pdu: Value = serde_json::from_str(event.pdu.get())?;

	pdu["content"]["displayname"] = json!("Retried");

	Ok(Prepared {
		event_id: event.event_id.clone(),
		pdu: to_raw_value(&pdu)?,
	})
}

async fn replayed(
	services: &Services,
	base: &str,
	room_id: &RoomId,
	retry: &Prepared,
	stored: &Value,
) -> Result<Value> {
	let replay = answered(services, base, Route::Join, room_id, retry, StatusCode::OK).await?;

	assert_eq!(&replay["event"], stored, "the replayed copy came back");

	Ok(replay)
}

/// The events of a response's list as sorted JSON text.
///
/// The route answers them in no fixed order.
fn events(list: &Value) -> Vec<String> {
	list.as_array()
		.into_iter()
		.flatten()
		.map(ToString::to_string)
		.sorted_unstable()
		.collect()
}

/// Makes a join one that came through another resident and was then redacted.
///
/// It lacks this server's signature, and its content hash no longer matches,
/// since redaction dropped its `origin`.
fn redacted_elsewhere(mut pdu: CanonicalJsonObject) -> CanonicalJsonObject {
	let signature = CanonicalJsonValue::String("signature".into());
	let keys = CanonicalJsonValue::Object([("ed25519:1".into(), signature)].into());
	let signatures = CanonicalJsonValue::Object([(DENIED_ORIGIN.into(), keys)].into());

	pdu.remove("origin");
	pdu.insert("signatures".into(), signatures);
	pdu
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

/// A room whose ACL allows nobody refuses a join from any server.
///
/// The join was made while the public room had no ACL.
async fn assert_closed_room(
	services: &Services,
	base: &str,
	admin: &UserId,
	room_id: &RoomId,
) -> Result {
	let allow_ip_literals = true;
	let closed = RoomServerAclEventContent::new(allow_ip_literals, Vec::new(), Vec::new());
	let join = submission(services, Route::Join, room_id, "closed-join", None).await?;

	append_state(services, admin, room_id, &closed).await?;

	let body = forbidden(services, base, Route::Join, room_id, &join).await?;

	let refused_by_acl = body["error"]
		.as_str()
		.is_some_and(|error| error.contains("room ACL"));

	assert!(refused_by_acl, "{body}");

	assert!(!timelined(services, &join.event_id).await?, "refused join entered the timeline");

	Ok(())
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
	let user_id = register_account(services, localpart, PASSWORD).await?;
	let event = prepare(services, &user_id, room_id, route.membership()).await?;

	with_field(services, room_id, &event, "origin", origin).await
}

/// Rebuilds the event with a field set to the given value, or removed.
///
/// The content hash, signature and event ID are computed again after the
/// change, so the route receives a validly signed event.
#[tracing::instrument(level = "debug", skip_all)]
async fn with_field(
	services: &Services,
	room_id: &RoomId,
	event: &Prepared,
	key: &str,
	value: Option<CanonicalJsonValue>,
) -> Result<Prepared> {
	let room_version = services.state.get_room_version(room_id).await?;
	let pdu: CanonicalJsonObject = serde_json::from_str(event.pdu.get())?;
	let pdu = resigned(services, pdu, key, value, &room_version)?;
	let event_id = gen_event_id(&pdu, &room_version)?;
	let pdu = to_raw_value(&pdu)?;

	Ok(Prepared { event_id, pdu })
}

fn resigned(
	services: &Services,
	mut pdu: CanonicalJsonObject,
	key: &str,
	value: Option<CanonicalJsonValue>,
	room_version: &RoomVersionId,
) -> Result<CanonicalJsonObject> {
	match value {
		| Some(value) => pdu.insert(key.into(), value),
		| None => pdu.remove(key),
	};

	services
		.server_keys
		.hash_and_sign_event(&mut pdu, room_version)?;

	Ok(pdu)
}

/// A membership template is served without a signature or a content hash on
/// all three routes.
///
/// This server's signature on a restricted join is its authorisation, which
/// only `send_join` gives.
#[tracing::instrument(level = "debug", skip_all)]
async fn assert_templates_unsigned(
	services: &Services,
	base: &str,
	admin: &UserId,
	room_id: &RoomId,
) -> Result {
	let user_id = register_account(services, "template-user", PASSWORD).await?;
	let ver = vec![services.state.get_room_version(room_id).await?];
	let mut join = MakeJoinRequest::new(room_id.to_owned(), user_id.clone()); // non_exhaustive
	let mut knock = MakeKnockRequest::new(room_id.to_owned(), user_id); // non_exhaustive
	let leave = MakeLeaveRequest::new(room_id.to_owned(), admin.to_owned());

	join.ver.clone_from(&ver);
	knock.ver = ver;

	assert_unsigned(Route::Join, send(services, base, join).await?)?;
	assert_unsigned(Route::Leave, send(services, base, leave).await?)?;
	set_knock_rule(services, admin, room_id).await?;
	assert_unsigned(Route::Knock, send(services, base, knock).await?)
}

fn assert_unsigned(route: Route, (status, body): (u16, String)) -> Result {
	let answer: Value = serde_json::from_str(&body)?;
	let event = &answer["event"];

	assert_eq!(status, 200, "{route:?}: {body}");
	assert_eq!(event["type"], "m.room.member", "{route:?}: {body}");
	assert!(event.get("signatures").is_none(), "{route:?}: the template is signed: {body}");
	assert!(
		event.get("hashes").is_none(),
		"{route:?}: the template has a content hash: {body}"
	);

	Ok(())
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
