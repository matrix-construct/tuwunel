#![cfg(test)]

use std::{
	net::TcpListener,
	sync::{Arc, Mutex, MutexGuard},
};

use axum::{
	Json, Router,
	extract::State,
	http::{StatusCode, Uri},
	response::{IntoResponse, Response},
};
use futures::future::pending;
use serde_json::{Value, json};
use tuwunel_core::{
	Result, implement,
	ruma::{
		OwnedRoomId, OwnedServerName, RoomId, ServerName, UserId,
		events::{
			AnyStrippedStateEvent,
			room::member::{MembershipState, RoomMemberEventContent},
		},
		serde::Raw,
	},
};
use tuwunel_matrix::PduCount;
use tuwunel_service::{Services, rooms::state_cache::MembershipUpdate};

use self::{
	client::{Client, register},
	fixture::boot,
	membership::room_path,
	stub::{Stub, serve, server_name},
};

#[expect(dead_code)] // The rooms are another server's, so none is created here.
mod client;

mod fixture;

#[expect(dead_code)] // The outcome of each action is the case's to judge.
#[path = "client/membership.rs"]
mod membership;

#[path = "fixture/stub.rs"]
mod stub;

const TOKEN: &str = "invite-failover-invited-user-access-token";

/// Two servers where nothing listens.
///
/// Their names sort after every stub's, so a list read from its end meets them
/// first.
const DOWN: [&str; 2] = ["127.0.0.3:2", "127.0.0.3:3"];

const FIRST: &str = "127.0.0.1";
const LAST: &str = "127.0.0.2";

/// Has a server bound to [`LAST`] asked after every other, the inviter's
/// included.
const LAST_ASKED: &str = r#"rooms.joins.deprioritize_servers=["^127\\.0\\.0\\.2$"]"#;

/// How an invite can be answered: the client's action, and what a server is
/// asked for to carry it out.
const ACTIONS: [(&str, &str, &str); 2] =
	[("join", "make_join", "send_join"), ("leave", "make_leave", "send_leave")];

/// How a server answers a make_join or make_leave, and then the event sent.
///
/// Every other request, and a sent event that is taken, gets an empty success.
#[derive(Clone, Copy)]
enum Habit {
	/// Gives a template and takes the event.
	Helps,

	/// Gives a template naming one of its own users as the authoriser, and fails
	/// to take the event.
	FailsAuthorised,

	/// Gives a template and fails to take the event.
	Fails,

	/// Refuses the user.
	Refuses,

	/// Gives a template and then refuses the user.
	RefusesLate,

	/// Takes the connection and never answers.
	Silent,
}

/// One request a server got, by its endpoint and the last ID in its path.
///
/// That is the user's ID when a template is asked for, and the event's ID when
/// the event is sent.
type Asked = (String, String);

struct Server {
	name: OwnedServerName,
	habit: Habit,
	asked: Mutex<Vec<Asked>>,
}

struct Invited<'a> {
	services: &'a Services,
	client: Client<'a>,
	user_id: &'a UserId,
}

/// Accepting or declining an invite goes through each server it names until one
/// helps, or one refuses whose word is final.
///
/// The invites are recorded as from another server, so this one is not in the
/// rooms. A server's log of what it was asked is the outcome under test, since
/// no stub gives a room's state and so no join succeeds.
#[test]
fn an_invite_is_answered_through_each_server_it_names() -> Result {
	let options = stub::OPTIONS.into_iter().chain([LAST_ASKED]);

	boot("invite-failover", options, exercise)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	let user_id = &register(services, "invited", TOKEN).await?;
	let client = Client { services, base, token: TOKEN };
	let invited = &Invited { services, client, user_id };

	the_last_name_is_asked(invited).await?;
	the_inviters_refusal_is_final(invited).await?;
	a_named_refusal_waits_for_the_inviter(invited).await?;
	a_refusal_ends_the_rounds(invited).await?;
	a_failed_send_goes_on(invited).await?;
	a_late_refusal_is_final(invited).await?;
	an_authorised_join_stays_with_its_server(invited).await?;
	a_silent_inviter_leaves_time(invited).await
}

/// The second server named answers for the first and for the inviter's.
///
/// Nothing listens at those two, whose failure ends nothing.
#[tracing::instrument(level = "debug", skip_all)]
async fn the_last_name_is_asked(invited: &Invited<'_>) -> Result {
	let (up, _up_stub) = server(invited.services, FIRST, Habit::Helps).await?;
	let inviter = ServerName::parse(DOWN[0])?;
	let down = ServerName::parse(DOWN[1])?;

	for (action, make, send) in ACTIONS {
		let room_id = invited
			.invite(action, &inviter, &[&down, &up.name])
			.await?;

		invited.answer(&room_id, action).await?;

		assert!(up.count(make) > 0, "{action}: the server was not asked for a template");
		assert!(up.count(send) > 0, "{action}: the server was not sent the event");
	}

	Ok(())
}

/// The inviter's server refuses, so no other is asked and it is asked once.
///
/// The user reads its refusal of the join, and a refused decline still clears the
/// invite.
#[tracing::instrument(level = "debug", skip_all)]
async fn the_inviters_refusal_is_final(invited: &Invited<'_>) -> Result {
	let (inviter, _inviter_stub) = server(invited.services, FIRST, Habit::Refuses).await?;
	let (other, _other_stub) = server(invited.services, FIRST, Habit::Helps).await?;

	for (action, make, _) in ACTIONS {
		let room_id = invited
			.invite(action, &inviter.name, &[&other.name])
			.await?;

		let (status, body) = invited.answer(&room_id, action).await?;

		assert_eq!(inviter.count(make), 1, "{action}: the inviter's server was asked again");
		assert_eq!(other.count(make), 0, "{action}: the search went on past the refusal");

		if action == "join" {
			assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
			assert_eq!(body["errcode"], "M_FORBIDDEN", "{body}");
		}
	}

	Ok(())
}

/// A named server's refusal is not final before the inviter's is asked.
///
/// The invite may not have reached that server yet, while the inviter's always
/// knows of it.
#[tracing::instrument(level = "debug", skip_all)]
async fn a_named_refusal_waits_for_the_inviter(invited: &Invited<'_>) -> Result {
	let (inviter, _inviter_stub) = server(invited.services, LAST, Habit::Helps).await?;
	let (named, _named_stub) = server(invited.services, FIRST, Habit::Refuses).await?;
	let room_id = invited
		.invite("waits", &inviter.name, &[&named.name])
		.await?;

	invited.answer(&room_id, "join").await?;

	assert_eq!(named.count("make_join"), 1, "the named server was not asked first");
	assert_eq!(inviter.count("make_join"), 1, "the inviter's server was not asked");

	Ok(())
}

/// A refusal ends the rounds, though a server asked after it gave a template.
///
/// The refusing server is not the invite's, so it does not end the search. The
/// one after it fails to take the join, and the user reads the refusal.
#[tracing::instrument(level = "debug", skip_all)]
async fn a_refusal_ends_the_rounds(invited: &Invited<'_>) -> Result {
	let (refuses, _refuses_stub) = server(invited.services, FIRST, Habit::Refuses).await?;
	let (inviter, _inviter_stub) = server(invited.services, FIRST, Habit::Fails).await?;
	let room_id = invited
		.invite("rounds", &inviter.name, &[])
		.await?;

	let action = format!("join?via={}", refuses.name);
	let (status, body) = invited.answer(&room_id, &action).await?;

	assert_eq!(refuses.count("make_join"), 1, "another round was made after a refusal");
	assert_eq!(inviter.count("make_join"), 1, "the refusal of a server not named was final");
	assert_eq!((status, &body["errcode"]), (StatusCode::FORBIDDEN, &json!("M_FORBIDDEN")));

	Ok(())
}

/// An event the first server does not take goes on to the next.
///
/// It is the same event, so the user cannot join or decline twice.
#[tracing::instrument(level = "debug", skip_all)]
async fn a_failed_send_goes_on(invited: &Invited<'_>) -> Result {
	let (inviter, _inviter_stub) = server(invited.services, FIRST, Habit::Fails).await?;
	let (other, _other_stub) = server(invited.services, FIRST, Habit::Helps).await?;

	for (action, make, send) in ACTIONS {
		let room_id = invited
			.invite(&format!("{action}-sent"), &inviter.name, &[&other.name])
			.await?;

		invited.answer(&room_id, action).await?;

		let sent = inviter.first(send);

		assert!(sent.is_some(), "{action}: the first server was not sent the event");
		assert_eq!(other.first(send), sent, "{action}: the second got another event");
		assert_eq!(other.count(make), 0, "{action}: the second was asked for a template");
	}

	Ok(())
}

/// A server that gave the template refuses the event, which ends the search.
///
/// The inviter's server is down and was asked for a template before it.
#[tracing::instrument(level = "debug", skip_all)]
async fn a_late_refusal_is_final(invited: &Invited<'_>) -> Result {
	let (refuses, _refuses_stub) = server(invited.services, FIRST, Habit::RefusesLate).await?;

	let (other, _other_stub) = server(invited.services, FIRST, Habit::Helps).await?;
	let inviter = ServerName::parse(DOWN[0])?;

	for (action, _, send) in ACTIONS {
		let room_id = invited
			.invite(&format!("{action}-late"), &inviter, &[&refuses.name, &other.name])
			.await?;

		invited.answer(&room_id, action).await?;

		assert_eq!(refuses.count(send), 1, "{action}: the event was not sent once");
		assert_eq!(other.count(send), 0, "{action}: the event went on past the refusal");
	}

	Ok(())
}

/// A join that names an authorising user goes to that user's server alone.
///
/// No other server can add the signature the join needs.
#[tracing::instrument(level = "debug", skip_all)]
async fn an_authorised_join_stays_with_its_server(invited: &Invited<'_>) -> Result {
	let (inviter, _inviter_stub) =
		server(invited.services, FIRST, Habit::FailsAuthorised).await?;

	let (other, _other_stub) = server(invited.services, FIRST, Habit::Helps).await?;
	let room_id = invited
		.invite("authorised", &inviter.name, &[&other.name])
		.await?;

	invited.answer(&room_id, "join").await?;

	assert!(inviter.count("send_join") > 0, "the join was not sent");
	assert_eq!(other.count("send_join"), 0, "the join went to a server that cannot sign it");

	Ok(())
}

/// Two silent servers leave a third the time to take a declined invite.
///
/// Each has a share of the limit. With all of it, the first would leave the
/// second a few seconds and the third none.
#[tracing::instrument(level = "debug", skip_all)]
async fn a_silent_inviter_leaves_time(invited: &Invited<'_>) -> Result {
	let (inviter, _inviter_stub) = server(invited.services, FIRST, Habit::Silent).await?;
	let (silent, _silent_stub) = server(invited.services, FIRST, Habit::Silent).await?;
	let (other, _other_stub) = server(invited.services, FIRST, Habit::Helps).await?;
	let room_id = invited
		.invite("silent", &inviter.name, &[&silent.name, &other.name])
		.await?;

	invited.answer(&room_id, "leave").await?;

	assert_eq!(inviter.count("make_leave"), 1, "the inviter's server was not asked");
	assert_eq!(silent.count("make_leave"), 1, "the first server named was not asked");
	assert_eq!(other.count("make_leave"), 1, "no time was left for the next server");
	assert_eq!(other.count("send_leave"), 1, "the decline was not sent");

	Ok(())
}

/// Records an invite to a room of its own, as from the inviter's server.
///
/// The room's ID names a server where nothing listens.
#[implement(Invited, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn invite(
	&self,
	name: &str,
	inviter: &ServerName,
	named: &[&ServerName],
) -> Result<OwnedRoomId> {
	let &Self { services, user_id, .. } = self;
	let room_id = RoomId::parse(format!("!{name}-{}:{}", inviter.port().unwrap_or(0), DOWN[0]))?;
	let sender = UserId::parse_with_server_name("inviter", inviter)?;
	let event = json!({
		"type": "m.room.member",
		"state_key": user_id,
		"sender": sender,
		"content": { "membership": "invite" },
	});

	let event: Raw<AnyStrippedStateEvent> = Raw::new(&event)?.cast_unchecked();
	let named = named
		.iter()
		.copied()
		.map(ToOwned::to_owned)
		.collect();

	let count = services.globals.next_count();

	services
		.state_cache
		.update_membership(MembershipUpdate {
			room_id: &room_id,
			user_id,
			membership_event: RoomMemberEventContent::new(MembershipState::Invite),
			sender: &sender,
			last_state: Some(vec![event]),
			invite_via: Some(named),
			invite_event: None,
			update_joined_count: false,
			replaced_join: None,
			copy_push_rule: false,
			count: PduCount::Normal(*count),
		})
		.await?;

	Ok(room_id)
}

/// Joins or leaves the room as the user, and returns the status and body.
///
/// A leave always succeeds and takes the invite with it.
#[implement(Invited, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn answer(&self, room_id: &RoomId, action: &str) -> Result<(StatusCode, Value)> {
	let path = match action.strip_prefix("join") {
		| Some(query) => format!("join/{room_id}{query}"),
		| None => room_path(room_id, action),
	};

	let url = self.client.url(&path);
	let response = self.client.post_url(&url, &json!({})).await?;
	let status = response.status();
	let body = response.json().await?;

	if action == "leave" {
		let invited = self
			.services
			.state_cache
			.is_invited(self.user_id, room_id)
			.await;

		assert_eq!(status, StatusCode::OK, "{body}");
		assert!(!invited, "the declined invite is still there");
	}

	Ok((status, body))
}

/// Starts a server on a loopback address.
///
/// It answers until its stub drops.
#[tracing::instrument(level = "debug", skip_all)]
async fn server(services: &Services, address: &str, habit: Habit) -> Result<(Arc<Server>, Stub)> {
	let listener = TcpListener::bind((address, 0))?;
	let server = Arc::new(Server {
		name: server_name(&listener)?,
		habit,
		asked: Mutex::default(),
	});

	let app = Router::new()
		.fallback(respond)
		.with_state(server.clone());

	let stub = serve(services, listener, app).await?;

	Ok((server, stub))
}

#[tracing::instrument(level = "debug", skip_all)]
async fn respond(State(server): State<Arc<Server>>, uri: Uri) -> Response {
	let segments: Vec<_> = uri.path().split('/').skip(4).collect();
	let [endpoint, room_id, id] = segments[..] else {
		return Json(json!({})).into_response();
	};

	server
		.log()
		.push((endpoint.to_owned(), id.to_owned()));

	let sends = endpoint.starts_with("send_");
	let refuse = || {
		let refusal = json!({ "errcode": "M_FORBIDDEN", "error": "You are not wanted here." });

		(StatusCode::FORBIDDEN, Json(refusal)).into_response()
	};

	let failure = json!({ "errcode": "M_UNKNOWN", "error": "Out of order." });

	match server.habit {
		| Habit::Silent => pending().await,
		| Habit::RefusesLate if sends => refuse(),
		| Habit::Refuses => refuse(),
		| Habit::Fails | Habit::FailsAuthorised if sends =>
			(StatusCode::INTERNAL_SERVER_ERROR, Json(failure)).into_response(),
		| _ if sends => Json(json!({})).into_response(),
		| habit => {
			let authoriser = matches!(habit, Habit::FailsAuthorised)
				.then(|| format!("@member:{}", server.name));

			Json(template(endpoint, room_id, id, authoriser)).into_response()
		},
	}
}

#[implement(Server)]
#[inline]
fn log(&self) -> MutexGuard<'_, Vec<Asked>> { self.asked.lock().expect("no holder panics") }

fn template(endpoint: &str, room_id: &str, user_id: &str, authoriser: Option<String>) -> Value {
	let decoded = |id: &str| {
		id.replace("%3A", ":")
			.replace("%21", "!")
			.replace("%40", "@")
	};

	let (room_id, user_id) = (decoded(room_id), decoded(user_id));
	let membership = endpoint.trim_start_matches("make_");
	let content = match authoriser {
		| Some(user) => json!({
			"membership": membership,
			"join_authorised_via_users_server": user,
		}),
		| None => json!({ "membership": membership }),
	};

	json!({
		"room_version": "11",
		"event": {
			"type": "m.room.member",
			"room_id": room_id,
			"sender": user_id,
			"state_key": user_id,
			"content": content,
			"prev_events": [],
			"auth_events": [],
			"depth": 1,
		},
	})
}

#[implement(Server)]
fn count(&self, endpoint: &str) -> usize {
	self.log()
		.iter()
		.filter(|(asked, _)| asked == endpoint)
		.count()
}

#[implement(Server)]
fn first(&self, endpoint: &str) -> Option<String> {
	self.log()
		.iter()
		.find(|(asked, _)| asked == endpoint)
		.map(|(_, id)| id.clone())
}
