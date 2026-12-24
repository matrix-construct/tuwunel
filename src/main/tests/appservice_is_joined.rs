#![cfg(test)]

use futures::{
	StreamExt, TryStreamExt,
	future::ready,
	stream::{iter, try_unfold},
};
use reqwest::Response;
use serde_json::{Value, json};
use tokio::{
	net::TcpListener,
	spawn,
	sync::mpsc::{UnboundedReceiver, unbounded_channel},
};
use tuwunel_core::{
	Error, Result, err,
	http::{HeaderValue, Request, header::AUTHORIZATION},
	itertools::Itertools,
	ruma::{
		RoomId, UserId,
		api::{
			appservice::Registration,
			federation::authentication::{XMatrix, XMatrixSigningInput},
		},
		device_id,
		events::room::member::MembershipState,
		to_device::DeviceIdOrAllDevices,
	},
};
use tuwunel_service::{Services, appservice::IS_JOINED_SCOPE, users::NewDevice};

use self::{
	bridge::Bridge,
	client::{Client, accepted, field, register},
	fixture::boot,
	state_cache::membership_update,
	stub::{Stub, parse, recv_txn, register as register_stub, serve},
	to_device::stored,
};

mod client;
mod fixture;

#[path = "appservice/bridge.rs"]
mod bridge;

#[expect(dead_code)] // Only the raw GET is used from the GET add-on.
#[path = "client/get.rs"]
mod get;

#[path = "fixture/state_cache.rs"]
mod state_cache;

#[path = "appservice/stub.rs"]
mod stub;

#[path = "fixture/to_device.rs"]
mod to_device;

/// The transactions a stub bridge received, as their IDs and bodies.
type Transactions = UnboundedReceiver<(String, Vec<u8>)>;

const OWNER_TOKEN: &str = "appservice-is-joined-owner-token";
const OUTSIDER_TOKEN: &str = "appservice-is-joined-outsider-token";
const SCOPED_TOKEN: &str = "appservice-is-joined-scoped-token";
const UNSCOPED_TOKEN: &str = "appservice-is-joined-unscoped-token";
const INLINE_TOKEN: &str = "appservice-is-joined-inline-token";
const REMOTE: &str = "remote.invalid";
const STABLE_SCOPE: &str = "urn:matrix:client:rooms:is_joined";

/// MSC4502: only an appservice holding the scope learns room membership.
///
/// A query for a local or remote user or server answers from the room's
/// records, and a query for an unknown subject or room answers `false`. A
/// masquerading appservice keeps its scope, while a user token or an unscoped
/// appservice is refused, and an unparsable room, user or server is an invalid
/// parameter. Once this server leaves, a query for a remote member
/// still recorded as joined answers `false`. An unknown scope is ignored at
/// load and refused at registration, and the `.*` namespace these
/// registrations claim admits federated to-device only for devices that exist.
#[test]
fn scoped_appservice_queries_room_membership() -> Result {
	let token = format!(r#"appservice.inline.as_token="{INLINE_TOKEN}""#);
	let scopes = format!(r#"appservice.inline.scopes=["{IS_JOINED_SCOPE}","{STABLE_SCOPE}"]"#);
	let inline = [
		token.as_str(),
		r#"appservice.inline.hs_token="appservice-is-joined-inline-hs-token""#,
		r#"appservice.inline.sender_localpart="inline_bot""#,
		scopes.as_str(),
	];

	boot("appservice-is-joined", inline, exercise)
}

async fn exercise(services: &Services, base: &str) -> Result {
	let owner_id = register(services, "is_joined_owner", OWNER_TOKEN).await?;
	let outsider_id = register(services, "is_joined_outsider", OUTSIDER_TOKEN).await?;

	register_appservice(services, "scoped", SCOPED_TOKEN, &[IS_JOINED_SCOPE]).await?;
	register_appservice(services, "unscoped", UNSCOPED_TOKEN, &[]).await?;

	let unknown =
		register_appservice(services, "unknown", "is-joined-unknown", &[STABLE_SCOPE]).await;

	assert!(unknown.is_err(), "registering an unknown scope succeeded");

	let owner = Client { services, base, token: OWNER_TOKEN };
	let scoped = Client { services, base, token: SCOPED_TOKEN };
	let unscoped = Client { services, base, token: UNSCOPED_TOKEN };
	let inline = Client { services, base, token: INLINE_TOKEN };
	let ours = services.globals.server_name();
	let room_id = owner.create_room(&json!({})).await?;
	let remote_id = UserId::parse(format!("@remote:{REMOTE}"))?;

	services
		.state_cache
		.update_membership(membership_update(
			&room_id,
			&remote_id,
			MembershipState::Join,
			*services.globals.next_count(),
		))
		.await?;

	for (query, expected) in [
		(format!("mxid={owner_id}"), true),
		(format!("mxid={outsider_id}"), false),
		(format!("mxid={remote_id}"), true),
		(format!("mxid=@stranger:{REMOTE}"), false),
		(format!("server_name={ours}"), true),
		(format!("server_name={REMOTE}"), true),
		("server_name=unknown.invalid".to_owned(), false),
		(format!("mxid={owner_id}&user_id=@lk_alice:{ours}"), true),
	] {
		assert_eq!(joined(&scoped, &room_id, &query).await?, expected, "{query}");
	}

	let unknown_room = RoomId::parse(format!("!unknown:{ours}"))?;
	let own = format!("mxid={owner_id}");
	let both = format!("{own}&server_name={ours}");

	assert!(!joined(&scoped, &unknown_room, &own).await?, "an unknown room is joined");
	assert!(joined(&inline, &room_id, &own).await?, "the inline scope was not granted");

	let known = room_id.as_str();

	for (client, room, query, expected) in [
		(&scoped, known, both.as_str(), (400, "M_MISSING_PARAM")),
		(&scoped, known, "", (400, "M_MISSING_PARAM")),
		(&scoped, known, "mxid=not-a-user-id", (400, "M_INVALID_PARAM")),
		(&scoped, known, "server_name=not%20a%20server", (400, "M_INVALID_PARAM")),
		(&scoped, "not-a-room", own.as_str(), (400, "M_INVALID_PARAM")),
		(&owner, known, own.as_str(), (403, "M_FORBIDDEN")),
		(&unscoped, known, own.as_str(), (403, "M_FORBIDDEN")),
	] {
		let (status, errcode) = refusal(client, room, query).await?;

		assert_eq!((status, errcode.as_str()), expected, "{room} {query}");
	}

	owner
		.post(&format!("rooms/{room_id}/leave"), &json!({}))
		.await?;

	assert!(
		services
			.state_cache
			.is_joined(&remote_id, &room_id)
			.await,
		"the remote member's join outlives our departure"
	);

	for query in [format!("mxid={remote_id}"), format!("server_name={REMOTE}"), own] {
		assert!(!joined(&scoped, &room_id, &query).await?, "{query} after our server left");
	}

	let versions = owner
		.get_url(&owner.client_url("", "versions"))
		.await?;

	let advertised = accepted(versions).await?["unstable_features"]["io.element.msc4502"] == true;

	assert!(advertised, "/versions does not advertise io.element.msc4502");

	federated_to_device(services, base, &owner_id, &outsider_id).await
}

/// Deliver federated to-device events to named devices of local ids, and count
/// the rows each got.
///
/// The transaction comes from this server itself, signed with its own key as a
/// peer would sign it. Every id matches the `.*` namespace; only a device that
/// exists gets its event, whether or not its account has a password. A device
/// made up, removed or lost to a deactivation gets nothing, and neither does an
/// id with no account.
///
/// A bridge claiming the same namespace receives the events of every account
/// that exists, whatever its devices, and none of the id without one.
async fn federated_to_device(
	services: &Services,
	base: &str,
	owner_id: &UserId,
	outsider_id: &UserId,
) -> Result {
	let users = &services.users;
	let ours = services.globals.server_name();
	let ghost = UserId::parse(format!("@is_joined_ghost:{ours}"))?;
	let bot = UserId::parse(format!("@scoped_bot:{ours}"))?;

	for (user_id, device_id) in [
		(owner_id, device_id!("OWNER")),
		(owner_id, device_id!("REMOVED")),
		(&bot, device_id!("BOT")),
		(outsider_id, device_id!("OUTSIDER")),
	] {
		let new_device = NewDevice {
			device_id: Some(device_id),
			..Default::default()
		};

		users.create_device(user_id, new_device).await?;
	}

	users
		.remove_device(owner_id, device_id!("REMOVED"))
		.await;

	users.deactivate_account(outsider_id).await?;

	let listener = TcpListener::bind("127.0.0.1:0").await?;
	let url = format!("http://{}", listener.local_addr()?);
	let (tx, mut rx) = unbounded_channel();
	let stub = spawn(serve(listener, tx));

	register_stub(services, &Stub {
		id: "receiving",
		url: &url,
		sender_localpart: "receiving_bot",
		users: ".*",
		msc3202: false,
		ephemeral: false,
	})
	.await?;

	let event = json!({ "n": 1 });
	let messages = json!({
		owner_id.as_str(): { "OWNER": event, "UNKNOWN": event, "REMOVED": event },
		bot.as_str(): { "BOT": event },
		outsider_id.as_str(): { "OUTSIDER": event },
		ghost.as_str(): { "GHOST": event },
	});

	let edu = json!({
		"edu_type": "m.direct_to_device",
		"content": {
			"sender": owner_id,
			"type": "org.example.is_joined",
			"message_id": "is-joined-to-device",
			"messages": messages,
		},
	});

	let body = json!({ "origin": ours, "origin_server_ts": 1, "pdus": [], "edus": [edu] });
	let uri = format!("{base}/_matrix/federation/v1/send/is-joined-to-device");
	let body = serde_json::to_string(&body)?;
	let request = Request::builder()
		.method("PUT")
		.uri(&uri)
		.body(body.as_str())?;

	let input = XMatrixSigningInput::new(
		ours.to_owned(),
		ours.to_owned(),
		services.server_keys.keypair(),
	);

	let signature = XMatrix::sign_http_request(&request, input)
		.map_err(|e| err!("signing the transaction failed: {e}"))?;

	let response = services
		.client
		.clients
		.default
		.put(&uri)
		.header(AUTHORIZATION, HeaderValue::from(&signature))
		.body(body)
		.send()
		.await?;

	accepted(response).await?;

	for (user_id, device_id, expected) in [
		(owner_id, "OWNER", 1),
		(owner_id, "UNKNOWN", 0),
		(owner_id, "REMOVED", 0),
		(&bot, "BOT", 1),
		(outsider_id, "OUTSIDER", 0),
		(&ghost, "GHOST", 0),
	] {
		let rows = stored(services, user_id, device_id.into()).await;

		assert_eq!(rows, expected, "{user_id} {device_id}");
	}

	// Queued behind the transaction's events, so the bridge gets it last.
	let last = DeviceIdOrAllDevices::DeviceId(device_id!("LAST").to_owned());

	services
		.sending
		.send_to_device_local(owner_id, owner_id, &last, "org.example.is_joined", &event)
		.await?;

	let received = devices_until(&mut rx, "LAST").await?;

	stub.abort();

	assert_eq!(received, ["BOT", "OUTSIDER", "OWNER", "REMOVED", "UNKNOWN"]);

	Ok(())
}

/// The devices named by the to-device events a bridge receives before the one
/// for `last`, sorted.
async fn devices_until(rx: &mut Transactions, last: &str) -> Result<Vec<String>> {
	let devices: Vec<String> = try_unfold(rx, async |rx| {
		let (_, body) = recv_txn(rx).await?;

		Ok::<_, Error>(Some((named_devices(&parse(&body)?), rx)))
	})
	.map_ok(|devices| iter(devices).map(Ok::<_, Error>))
	.try_flatten()
	.try_take_while(|device| ready(Ok(device != last)))
	.try_collect()
	.await?;

	Ok(devices.into_iter().sorted_unstable().collect())
}

fn named_devices(txn: &Value) -> Vec<String> {
	txn["de.sorunome.msc2409.to_device"]
		.as_array()
		.into_iter()
		.flatten()
		.filter_map(|event| event["to_device_id"].as_str())
		.map(ToOwned::to_owned)
		.collect()
}

/// Register an appservice shaped like lk-jwt-service's registration.
///
/// It has no URL and claims every local user without exclusivity.
async fn register_appservice(
	services: &Services,
	id: &str,
	token: &str,
	scopes: &[&str],
) -> Result {
	let sender_localpart = format!("{id}_bot");
	let bridge = Bridge {
		id,
		token,
		sender_localpart: &sender_localpart,
		users: Some(".*"),
		aliases: None,
	};

	let scopes = scopes
		.iter()
		.copied()
		.map(ToOwned::to_owned)
		.collect();

	let exclusive = false;
	let registration = Registration { scopes, ..bridge.registration(exclusive) };

	services
		.appservice
		.register_appservice(registration)
		.await
}

async fn joined(client: &Client<'_>, room_id: &RoomId, query: &str) -> Result<bool> {
	let response = get_is_joined(client, room_id.as_str(), query).await?;

	accepted(response)
		.await?
		.get("joined")
		.and_then(Value::as_bool)
		.ok_or_else(|| err!("response omitted joined"))
}

async fn refusal(client: &Client<'_>, room_id: &str, query: &str) -> Result<(u16, String)> {
	let response = get_is_joined(client, room_id, query).await?;
	let status = response.status().as_u16();
	let body: Value = response.json().await?;

	Ok((status, field(&body, "errcode")?.to_owned()))
}

async fn get_is_joined(client: &Client<'_>, room_id: &str, query: &str) -> Result<Response> {
	let rest = format!("rooms/{room_id}/is_joined?{query}");
	let url = client.client_url("unstable/io.element.msc4502/", &rest);

	client.get_url(&url).await
}
