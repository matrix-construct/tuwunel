#![cfg(test)]

use std::{
	convert::identity,
	future::ready,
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
	routing::{any, get},
};
use serde_json::{Value, json, value::RawValue as RawJsonValue};
use tuwunel_core::{
	Result,
	ruma::{
		MilliSecondsSinceUnixEpoch, OwnedEventId, OwnedServerName, RoomId, UInt, UserId,
		events::room::{member::MembershipState, message::RoomMessageEventContent},
	},
	utils::future::within,
};
use tuwunel_matrix::pdu::PduBuilder;
use tuwunel_service::Services;

use self::{
	client::{Client, accepted, field, register},
	finish_stub::finish,
	fixture::boot,
	sign_pdu::sign_pdu,
	state_cache::membership_update,
	stub::{serve, server_name},
};

mod client;
mod fixture;

#[path = "fixture/finish_stub.rs"]
mod finish_stub;

#[path = "fixture/sign.rs"]
mod sign;

#[path = "fixture/sign_pdu.rs"]
mod sign_pdu;

#[path = "fixture/state_cache.rs"]
mod state_cache;

#[path = "fixture/stub.rs"]
mod stub;

const TOKEN: &str = "backfill-member-server-access-token-of-the-reader";

const TIMEOUT: Duration = Duration::from_secs(20);

struct Peer {
	older: Box<RawJsonValue>,
	asked: AtomicUsize,
}

/// A user pages back into history that only an ordinary member's server has.
///
/// That member has no raised power, the room has no main alias and the operator
/// trusts no server, so none of the usual servers is in the room.
#[test]
#[tracing::instrument(level = "debug")]
fn history_comes_from_an_ordinary_members_server() -> Result {
	let listener = TcpListener::bind(("127.0.0.1", 0))?;
	let peer = server_name(&listener)?;
	let options = stub::OPTIONS
		.into_iter()
		.chain(["federation.loopback=true", "federation.keys.trusted_servers=[]"]);

	boot("backfill-member-server", options, async move |services, base| {
		exercise(services, base, peer, listener).await
	})
}

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(
	services: &Services,
	base: &str,
	peer: OwnedServerName,
	listener: TcpListener,
) -> Result {
	let reader = register(services, "backfill-member-server", TOKEN).await?;
	let client = Client { services, base, token: TOKEN };
	let room = client.create_room(&json!({})).await?;
	let message = |body, ts| signed(services, &reader, &room, body, ts);
	let (older_id, older) = message("older", 10).await?;
	let (_, oldest) = message("oldest held", 20).await?;

	// Placed ahead of the create event, so the room's history has an open start.
	services
		.timeline
		.backfill_pdu(&room, services.globals.server_name(), oldest)
		.await?;

	let member = UserId::parse_with_server_name("member", &peer)?;
	let count = services.globals.next_count();
	let join = membership_update(&room, &member, MembershipState::Join, *count);

	services
		.state_cache
		.update_membership(join)
		.await?;

	drop(count);

	let state = Arc::new(Peer { older, asked: AtomicUsize::new(0) });
	let app = Router::new()
		.route("/_matrix/federation/v1/backfill/{room}", get(answer))
		.route("/{*rest}", any(|| ready(Json(json!({})))))
		.with_state(state.clone());

	let stub = serve(services, listener, app).await?;
	let read = within(TIMEOUT, read_back(&client, &room, &older_id), "paging back timed out")
		.await
		.and_then(identity);

	let outcome = read.map(|()| assert_eq!(state.asked.load(SeqCst), 1, "one request brings it"));

	finish(stub, outcome)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn signed(
	services: &Services,
	sender: &UserId,
	room: &RoomId,
	body: &str,
	ts: u64,
) -> Result<(OwnedEventId, Box<RawJsonValue>)> {
	let builder = PduBuilder {
		timestamp: Some(MilliSecondsSinceUnixEpoch(UInt::try_from(ts)?)),
		..PduBuilder::timeline(&RoomMessageEventContent::text_plain(body))
	};

	sign_pdu(services, sender, room, builder).await
}

/// Pages back past the oldest event held and looks for `older` there.
///
/// Paging back from the oldest stored event triggers a request to other servers.
#[tracing::instrument(level = "debug", skip_all)]
async fn read_back(client: &Client<'_>, room: &RoomId, older: &OwnedEventId) -> Result {
	let held = page(client, room, "").await?;
	let past = page(client, room, &format!("&from={}", field(&held, "end")?)).await?;
	let found = past["chunk"]
		.as_array()
		.into_iter()
		.flatten()
		.any(|event| event["event_id"] == older.as_str());

	assert!(found, "the member's server was not asked: {past}");

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn page(client: &Client<'_>, room: &RoomId, from: &str) -> Result<Value> {
	let url = client.url(&format!("rooms/{room}/messages?dir=b&limit=50{from}"));
	let response = client
		.services
		.client
		.clients
		.default
		.get(url)
		.bearer_auth(client.token)
		.send()
		.await?;

	accepted(response).await
}

async fn answer(State(peer): State<Arc<Peer>>) -> Json<Value> {
	peer.asked.fetch_add(1, SeqCst);

	let response = json!({
		"origin": "peer",
		"origin_server_ts": 0,
		"pdus": [peer.older],
	});

	Json(response)
}
