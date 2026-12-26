use std::sync::atomic::{AtomicUsize, Ordering};

use futures::future::ready;
use http::StatusCode;
use ruma::{
	OwnedServerName, ServerName,
	api::error::{Error as RumaError, ErrorBody, ErrorKind, StandardErrorBody},
	events::{AnyStrippedStateEvent, room::member::MembershipState},
	room_id,
	serde::Raw,
	user_id,
};
use serde_json::json;
use tuwunel_core::{Error, Result, config::Figment, err};

use super::{Invitation, MAX_INVITE_SERVERS, Route};
use crate::{
	federation::Candidates,
	rooms::state_cache::MembershipUpdate,
	test_utils::{fixture, membership_update},
};

const OURS: &str = "here.example";
const INVITER: &str = "inviter.example";
const NAMED: &str = "named.example";
const OTHER: &str = "other.example";
const SENDER: &str = "sender.example";

/// An invite leads to the inviter's server first.
///
/// Those named beside it follow, then the senders of its state; each once, ten in
/// all, and never this one.
#[test]
fn an_invite_names_the_inviters_server_first() {
	let state = [
		event("m.room.create", "", "@creator:creator.example"),
		event("m.room.member", "@alice:here.example", "@bob:inviter.example"),
		event("m.room.name", "", "@carol:here.example"),
	];

	let named = names(&["b.example", INVITER, OURS, "a.example", "b.example"]);
	let invite = invitation(named, &state);

	assert_eq!(invite.inviter, Some(name(INVITER)));
	assert_eq!(invite.named, names(&[INVITER, "b.example", "a.example"]));
	assert_eq!(invite.senders, names(&["creator.example"]));

	let many = numbered(20);

	let invite = invitation(many, &state);

	assert_eq!(invite.servers().count(), MAX_INVITE_SERVERS);
	assert_eq!(invite.named[..2], *names(&[INVITER, "n0.example"]));
}

/// No server is the inviter's without a remote inviter.
///
/// The user's member event can be missing from the state, or name a local user.
#[test]
fn an_invite_without_a_remote_inviter_has_none() {
	let state = [event("m.room.member", "@alice:here.example", "@bob:here.example")];

	assert_eq!(invitation(names(&[NAMED]), &state).inviter, None);
	assert_eq!(invitation(names(&[NAMED]), &[]).inviter, None);
	assert_eq!(invitation(names(&[NAMED]), &[]).named, names(&[NAMED]));
}

/// The servers a client names are asked alone when its user has no invite.
///
/// Another user's invite left names for the room. They serve a client that names
/// no other server, while the invited user goes through them in any case.
#[tokio::test]
async fn a_named_server_is_not_padded_without_an_invite() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room_id = room_id!("!room:owner.example");
	let invited = user_id!("@alice:localhost");
	let state = json!({
		"type": "m.room.member", "state_key": invited, "sender": "@bob:inviter.example",
		"content": { "membership": "invite" },
	});

	services
		.state_cache
		.update_membership(MembershipUpdate {
			last_state: Some(vec![Raw::new(&state)?.cast_unchecked()]),
			invite_via: Some([name(NAMED)].into()),
			update_joined_count: false,
			..membership_update(room_id, invited, MembershipState::Invite, 1)
		})
		.await?;

	let servers = async |user_id, via: &[&str]| {
		services
			.membership
			.join_route(user_id, room_id, None, &names(via))
			.await
			.servers
	};

	let other = user_id!("@carol:localhost");

	assert_eq!(servers(other, &[OTHER]).await, names(&[OTHER]));
	assert_eq!(servers(other, &[]).await, names(&["owner.example", NAMED]));
	assert_eq!(servers(invited, &[OTHER]).await, names(&[OTHER, INVITER, NAMED]));

	Ok(())
}

/// A refusal is final from a server the invite names once the inviter's was asked.
///
/// No other refusal is: a server that only sent some of the state may have left.
#[test]
fn only_a_named_servers_refusal_after_the_inviters_is_final() {
	let route = invited();
	let inviter_asked = true;
	let forbidden = |server| refusal(server, StatusCode::FORBIDDEN, ErrorKind::Forbidden);
	let not_found = refusal(INVITER, StatusCode::NOT_FOUND, ErrorKind::NotFound);
	let odd = refusal(INVITER, StatusCode::BAD_REQUEST, ErrorKind::Forbidden);
	let ours = err!(Request(Forbidden("This server refuses to ask it.")));

	assert!(route.is_final(inviter_asked, &forbidden(INVITER)));
	assert!(route.is_final(inviter_asked, &forbidden(NAMED)));

	assert!(!route.is_final(!inviter_asked, &forbidden(NAMED)), "the inviter was not asked");
	assert!(!route.is_final(inviter_asked, &forbidden(OTHER)), "the invite does not name it");
	assert!(
		!route.is_final(inviter_asked, &forbidden(SENDER)),
		"it sent state and is not named"
	);
	assert!(!route.is_final(inviter_asked, &not_found), "it does not know the room");
	assert!(!route.is_final(inviter_asked, &odd), "the status is another");
	assert!(!route.is_final(inviter_asked, &ours), "no server answered");

	let uninvited = Route::from(names(&[INVITER, NAMED]));

	assert!(!uninvited.is_final(inviter_asked, &forbidden(INVITER)), "no invite is pending");
}

/// The inviter's server counts as asked once a server after it gave a template.
///
/// Its refusal of the finished event is then final, and one from a server asked
/// ahead of the inviter's is not.
#[test]
fn the_inviter_was_asked_before_the_servers_after_it() {
	let route = invited();
	let asked = |server| route.inviter_precedes(&route.receivers(&name(server)));

	assert!(asked(NAMED), "the inviter's server comes before it");
	assert!(!asked(INVITER), "it is the inviter's own");
	assert!(!asked(OTHER), "it comes before the inviter's");
	assert!(!route.inviter_precedes(&route.servers), "nobody was asked yet");
}

/// A finished event goes on to the servers of an invite.
///
/// Without an invite it goes to the server that gave its template alone.
#[test]
fn only_an_invites_servers_are_sent_the_event_as_well() {
	let uninvited = Route::from(names(&[OTHER, NAMED]));

	assert_eq!(invited().receivers(&name(OTHER)), names(&[OTHER, INVITER, NAMED, SENDER]));
	assert_eq!(invited().receivers(&name(NAMED)), names(&[NAMED, INVITER, SENDER]));
	assert_eq!(uninvited.receivers(&name(OTHER)), names(&[OTHER]));
}

/// A failed search returns a peer's refusal, or else its last failure.
///
/// The refusal comes first here and is not final, so the others are asked too.
#[tokio::test]
async fn a_failed_search_returns_what_says_most() {
	let servers = names(&[OTHER, NAMED, "last.example"]);
	let route = Route::from(servers.clone());
	let failing = async |refuses: &str| {
		let answer = |server: &OwnedServerName| ready(refused_by(server, refuses));

		route
			.search(&servers, || true, answer)
			.await
			.expect_err("every server failed")
	};

	let refused = failing(OTHER).await;
	let failed = failing("").await;

	assert!(matches!(refused, Error::Federation(server, _) if server == OTHER));
	assert!(matches!(failed, Error::Federation(server, _) if server == "last.example"));
}

fn refused_by(server: &OwnedServerName, refuses: &str) -> Result {
	let (status, kind) = match server {
		| server if server == refuses => (StatusCode::FORBIDDEN, ErrorKind::Forbidden),
		| _ => (StatusCode::NOT_FOUND, ErrorKind::NotFound),
	};

	Err(refusal(server.as_str(), status, kind))
}

/// An answer comes with the refusal of a server asked before it.
///
/// The caller may fail later on and then owes the user that refusal.
#[tokio::test]
async fn an_answer_keeps_an_earlier_refusal() {
	let servers = names(&[OTHER, NAMED]);
	let route = Route::from(servers.clone());
	let after = async |refuses: &str| {
		let answer = |server: &OwnedServerName| match server {
			| server if server == NAMED => ready(Ok(())),
			| _ => ready(refused_by(server, refuses)),
		};

		route
			.search(&servers, || true, answer)
			.await
			.map(|((), refusal)| refusal.is_some())
			.expect("a server answered")
	};

	assert!(after(OTHER).await, "the refusal is lost");
	assert!(!after("").await, "another failure was kept");
}

/// A search asks its first server whatever the time, and no other once closed.
///
/// While it is open it asks every server, whatever each fails with.
#[tokio::test]
async fn a_search_ends_early() {
	let servers = numbered(30);
	let route = Route::from(servers.clone());
	let asked = async |open: bool, kind: ErrorKind| {
		let asked = AtomicUsize::new(0);
		let answer = |server: &OwnedServerName| {
			asked.fetch_add(1, Ordering::Relaxed);

			let error = refusal(server.as_str(), StatusCode::BAD_REQUEST, kind.clone());

			ready(Err(error))
		};

		let outcome: Result<((), _)> = route.search(&servers, || open, answer).await;

		assert!(outcome.is_err(), "no server answered");

		asked.into_inner()
	};

	let unsupported = ErrorKind::UnsupportedRoomVersion;

	assert_eq!(asked(false, ErrorKind::Unknown).await, 1);
	assert_eq!(asked(true, ErrorKind::Unknown).await, servers.len());
	assert_eq!(asked(true, unsupported).await, servers.len());
}

fn event(kind: &str, state_key: &str, sender: &str) -> Raw<AnyStrippedStateEvent> {
	let content = json!({ "membership": "invite", "name": "", "room_version": "11" });
	let event = json!({
		"type": kind, "state_key": state_key, "sender": sender, "content": content,
	});

	Raw::new(&event)
		.expect("an event")
		.cast_unchecked()
}

fn names(servers: &[&str]) -> Candidates { servers.iter().copied().map(name).collect() }

fn invitation(named: Candidates, state: &[Raw<AnyStrippedStateEvent>]) -> Invitation {
	Invitation::new(&name(OURS), user_id!("@alice:here.example"), named, state)
}

fn name(server: &str) -> OwnedServerName { ServerName::parse(server).expect("a server name") }

fn numbered(count: usize) -> Candidates {
	let servers = 0..count;

	servers
		.map(|n| name(&format!("n{n}.example")))
		.collect()
}

fn invited() -> Route {
	let invite = Invitation {
		inviter: Some(name(INVITER)),
		named: names(&[INVITER, NAMED]),
		senders: names(&[SENDER]),
	};

	Route {
		servers: names(&[OTHER, INVITER, NAMED]),
		invite,
	}
}

fn refusal(server: &str, status: StatusCode, kind: ErrorKind) -> Error {
	let body = StandardErrorBody::new(kind, "Refused.".into());

	Error::Federation(name(server), RumaError::new(status, ErrorBody::Standard(body)))
}
