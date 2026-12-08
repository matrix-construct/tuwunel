#![cfg(test)]
use std::{fs::remove_dir_all, net::TcpListener, pin::pin};

use futures::{FutureExt, future::join};
use reqwest::{Method, RequestBuilder};
use serde_json::{Value, json};
use tuwunel::{Args, Runtime, Server, async_run, async_start, async_stop};
use tuwunel_core::{
	Err, Result,
	ruma::{EventId, TransactionId, UserId},
};
use tuwunel_matrix::Event;
use tuwunel_service::{Services, users::NewDevice};

use self::{
	client::{Client, field, register, wait_until_ready},
	latest::latest,
	wait::waiting,
};

mod client;

#[path = "fixture/latest.rs"]
mod latest;

#[path = "client/membership.rs"]
#[expect(dead_code, reason = "Only the self-action is used.")]
mod membership;

#[path = "client/put.rs"]
mod put;

#[path = "fixture/wait.rs"]
mod wait;

const ADMIN_TOKEN: &str = "server-notices-admin-access-token";
const USER_TOKEN: &str = "server-notices-user-access-token-1";
const SERVER_TOKEN: &str = "server-notices-server-access-token";
const NOTICE: &str = "/_synapse/admin/v1/send_server_notice";
const TRANSACTION: &str = "/_synapse/admin/v1/send_server_notice/replay";
const FRESH: &str = "/_synapse/admin/v1/send_server_notice/fresh";
const HELD: &str = "/_synapse/admin/v1/send_server_notice/held";
const FRESH_TOKEN: &str = "server-notices-fresh-access-token-1";

/// Exercise notice authorization and membership through the HTTP router.
///
/// One isolated server supplies both notice and ordinary-room fixtures, so
/// their leave behavior is checked against the same identity and account data.
/// The admin room keeps a custom tag, so the notice room's `m.server_notice`
/// marker stands apart.
#[test]
fn authorization_and_notice_membership() -> Result {
	let listener = TcpListener::bind(("127.0.0.1", 0))?;
	let port = listener.local_addr()?.port();
	let database = Args::test_database_path("server-notices");

	let args = Args::default_test(&["fresh", "cleanup"])
		.with_database_path(&database)
		.with_loopback_listener(port)
		.with_option("listening=true")
		.with_option("admin.room.create=true")
		.with_option("admin.room.tag=\"u.admin-room\"")
		.with_option("registration.grant_admin_to_first_user=false")
		.with_option("registration.shared_secret=\"notices-test\"");

	let runtime = Runtime::new(Some(&args))?;
	let server = Server::new(Some(&args), Some(&runtime))?;
	let result = runtime.block_on(async {
		let services = async_start(&server).await?;
		let base = format!("http://127.0.0.1:{port}");

		drop(listener);

		let exercise = async {
			let outcome = exercise(&services, &base)
				.boxed_local() // Layout cut for the local-only boot fixture.
				.await;

			let shutdown = server.server.shutdown();

			outcome.and(shutdown)
		};

		let (running, outcome) = join(async_run(&server), exercise).await;

		drop(services);
		async_stop(&server).await?;
		running?;

		outcome
	});

	drop(runtime);
	remove_dir_all(database).ok();

	result
}

/// Establish distinct administrator and ordinary-user credentials.
///
/// Omitting the identity setting also exercises legacy `conduit` construction
/// and notice markers with the default server user.
async fn exercise(services: &Services, base: &str) -> Result {
	wait_until_ready(services, base).await?;
	assert_eq!(services.globals.server_user.localpart(), "conduit");

	let admin = register(services, "notice-admin", ADMIN_TOKEN).await?;
	let user = register(services, "notice-user", USER_TOKEN).await?;

	services.admin.make_user_admin(&admin).await?;
	let new_device = NewDevice {
		access_token: Some(SERVER_TOKEN),
		..Default::default()
	};

	services
		.users
		.create_device(&services.globals.server_user, new_device)
		.await?;

	precedence(services, base).await?;

	let admin = Client { services, base, token: ADMIN_TOKEN };
	let user_client = Client { services, base, token: USER_TOKEN };
	let server_client = Client { services, base, token: SERVER_TOKEN };
	let body = json!({
		"user_id": user,
		"content": {"msgtype": "m.text", "body": "notice"},
	})
	.to_string();

	let first = request(&admin, Method::POST, NOTICE, &body, 200).await?;
	let event = EventId::parse(field(&first, "event_id")?)?;
	let pdu = services.timeline.get_pdu(&event).await?;
	let room = pdu.room_id();
	let leave = format!("/_matrix/client/v3/rooms/{room}/leave");
	let join = format!("/_matrix/client/v3/rooms/{room}/join");

	assert!(services.state_cache.is_invited(&user, room).await);

	let rejected = request(&user_client, Method::POST, &leave, "{}", 403).await?;

	assert_eq!(rejected["errcode"], "M_CANNOT_LEAVE_SERVER_NOTICE_ROOM");
	request(&user_client, Method::POST, &join, "{}", 200).await?;
	request(&user_client, Method::POST, &leave, "{}", 200).await?;
	assert!(!services.state_cache.is_joined(&user, room).await);

	let sent = request(&admin, Method::PUT, TRANSACTION, &body, 200).await?;
	let replay = request(&admin, Method::PUT, TRANSACTION, &body, 200).await?;
	let event = EventId::parse(field(&sent, "event_id")?)?;
	let sent_pdu = services.timeline.get_pdu(&event).await?;

	assert_eq!(sent["event_id"], replay["event_id"]);
	assert_eq!(sent_pdu.room_id(), room);
	assert!(services.state_cache.is_invited(&user, room).await);
	ordinary_invite(&server_client, &user_client, &user).await?;
	foreign_invite(&admin, &server_client, &user_client, &user).await?;
	transactions(services, &admin).await
}

/// Check that only notice routes defer body failures until authorization.
///
/// Each credential class is tested against both JSON syntax and missing-field
/// failures, while registration retains its ordinary extractor behavior.
async fn precedence(services: &Services, base: &str) -> Result {
	for (token, expected) in [("", 401), ("invalid", 401), (USER_TOKEN, 403), (ADMIN_TOKEN, 400)]
	{
		let client = Client { services, base, token };

		for (method, path) in [(Method::POST, NOTICE), (Method::PUT, TRANSACTION)] {
			body_cases(&client, method, path, expected).await?;
		}
	}

	let client = Client { services, base, token: "" };
	let response =
		request(&client, Method::POST, "/_matrix/client/v3/register", "{", 400).await?;

	assert_eq!(response["errcode"], "M_NOT_JSON");

	let response = request(&client, Method::GET, "/_synapse/admin/v1/register", "", 200).await?;

	assert_ne!(field(&response, "nonce")?, "");

	Ok(())
}

/// Exercises empty, incomplete, and malformed bodies for one credential class.
///
/// Forbidden responses must retain their Matrix error code as well as HTTP status.
async fn body_cases(client: &Client<'_>, method: Method, path: &str, expected: u16) -> Result {
	for body in ["", " ", "{}", "{"] {
		let response = request(client, method.clone(), path, body, expected).await?;

		if expected == 403 {
			assert_eq!(response["errcode"], "M_FORBIDDEN");
		}
	}

	Ok(())
}

/// Reject an ordinary invitation whose creator is the server identity.
///
/// The missing tag must classify this room as ordinary even though its creator
/// and joined server member satisfy the other notice-marker checks.
async fn ordinary_invite(
	server_client: &Client<'_>,
	user_client: &Client<'_>,
	user: &UserId,
) -> Result {
	let services = user_client.services;
	let room = server_client
		.create_room(&json!({"invite": [user]}))
		.await?;

	assert!(services.state_cache.is_invited(user, &room).await);
	user_client.act(&room, "leave").await?;
	assert!(!services.state_cache.is_invited(user, &room).await);

	Ok(())
}

/// Reject an invitation to a tagged room the server joined but did not create.
///
/// The target's tag and the server's membership satisfy the other notice-marker
/// checks, so only the creator check keeps this room ordinary.
async fn foreign_invite(
	admin: &Client<'_>,
	server_client: &Client<'_>,
	user_client: &Client<'_>,
	user: &UserId,
) -> Result {
	let services = user_client.services;
	let server_user = &services.globals.server_user;
	let room = admin
		.create_room(&json!({"invite": [server_user, user]}))
		.await?;

	let standard_tag = format!("user/{user}/rooms/{room}/tags/m.server_notice");

	server_client.act(&room, "join").await?;
	user_client.put(&standard_tag, &json!({})).await?;
	user_client.act(&room, "leave").await?;
	assert!(!services.state_cache.is_invited(user, &room).await);

	Ok(())
}

/// Send notices through the transaction route.
///
/// A notice to a user with no notice room creates the room and invites before
/// it sends, and its replay answers that notice alone. A request arriving while
/// its transaction is held waits, and is answered from the response recorded
/// meanwhile rather than sending again.
async fn transactions(services: &Services, admin: &Client<'_>) -> Result {
	let fresh = register(services, "notice-fresh", FRESH_TOKEN).await?;
	let body = json!({
		"user_id": fresh,
		"content": {"msgtype": "m.text", "body": "fresh"},
	})
	.to_string();

	let sent = request(admin, Method::PUT, FRESH, &body, 200).await?;
	let notice = EventId::parse(field(&sent, "event_id")?)?;
	let room = services.timeline.get_pdu(&notice).await?.room_id;
	let replay = request(admin, Method::PUT, FRESH, &body, 200).await?;

	let invited = services
		.state_cache
		.is_invited(&fresh, &room)
		.await;

	assert_eq!(replay["event_id"], sent["event_id"], "the replay answered another notice");
	assert!(invited, "the notice invited no one");
	assert_eq!(latest(services, &room).await?, notice, "the replay sent another notice");

	let (admin_id, device, _) = services
		.users
		.find_from_token(ADMIN_TOKEN)
		.await?;

	let txn_id: &TransactionId = "held".into();
	let held = services.transaction_ids.lock(txn_id).await;
	let pending = request(admin, Method::PUT, HELD, &body, 200);
	let pending = pin!(pending);
	let Some(pending) = waiting(pending).await else {
		return Err!("the request did not wait for its transaction");
	};

	services
		.transaction_ids
		.add_txnid(&admin_id, Some(&device), txn_id, notice.as_bytes());

	drop(held);

	let answered = pending.await?;

	assert_eq!(answered["event_id"], notice.as_str(), "the request sent a notice of its own");
	assert_eq!(latest(services, &room).await?, notice, "a notice was sent meanwhile");

	Ok(())
}

/// Send an optional-token request and retain its JSON for precise assertions.
///
/// The status assertion includes the response body so a routing or fixture
/// failure is distinguishable from the intended protocol rejection.
async fn request(
	client: &Client<'_>,
	method: Method,
	path: &str,
	body: &str,
	expected: u16,
) -> Result<Value> {
	let request = client
		.services
		.client
		.clients
		.default
		.request(method, format!("{}{path}", client.base))
		.header("Content-Type", "application/json")
		.body(body.to_owned());

	let response = Some(client.token)
		.filter(|token| !token.is_empty())
		.into_iter()
		.fold(request, RequestBuilder::bearer_auth)
		.send()
		.await?;

	let status = response.status().as_u16();
	let response: Value = response.json().await?;

	assert_eq!(status, expected, "{path}: {response}");

	Ok(response)
}
