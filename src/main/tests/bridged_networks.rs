#![cfg(test)]

use std::net::TcpListener;

use axum::{
	Json, Router,
	routing::{get, post},
};
use futures::future::ready;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use tokio::sync::mpsc::unbounded_channel;
use tuwunel_core::{
	Result,
	ruma::{
		RoomId,
		api::{
			OutgoingRequest,
			federation::{
				authentication::ServerSignatures,
				directory::{
					get_public_rooms::v1::Request as ListRequest,
					get_public_rooms_filtered::v1::Request as SearchRequest,
				},
			},
			path_builder::SinglePath,
		},
		directory::RoomNetwork,
		uint,
	},
};
use tuwunel_service::Services;

use self::{
	answered::answered,
	bridge::Bridge,
	client::{Client, register},
	declaring::declare,
	federation::send,
	fixture::boot,
	stub::{serve, server_name},
};

#[expect(
	dead_code,
	reason = "Only registration and requests are used from the client harness."
)]
mod client;
#[expect(
	dead_code,
	reason = "Only plain sends are used from the federation harness."
)]
mod federation;
mod fixture;

#[path = "client/answered.rs"]
mod answered;

#[path = "appservice/bridge.rs"]
mod bridge;

#[path = "appservice/declaring.rs"]
mod declaring;

#[path = "fixture/plain_stub.rs"]
mod plain_stub;

#[path = "fixture/stub.rs"]
mod stub;

/// What one page of a directory held.
///
/// The number of rooms listed, the tokens of the pages before and after, and
/// the estimated total. The last three are as sent, since a page without a
/// neighbour leaves its token out rather than sending a null.
type Page = (usize, Option<Value>, Option<Value>, Option<Value>);

const TOKEN: &str = "bridged-networks-user-access-token";

/// How many rooms the directory lists.
///
/// It is one more than a page holds, so a page and the whole directory differ.
const PUBLISHED: usize = 101;

/// The networks bridges declare can be told apart and chosen in the directory.
///
/// Each network carries an identifier of its own. The room directory answers
/// for the network a request names, here or on the server the request is sent
/// on to; no bridge can publish a room, so a bridge's network has none.
#[test]
fn bridged_networks() -> Result {
	let options = stub::OPTIONS
		.into_iter()
		.chain(["directory.rooms.allow_over_federation=true", "federation.loopback=true"]);

	boot("bridged-networks", options, exercise)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	register(services, "browser", TOKEN).await?;

	let client = Client { services, base, token: TOKEN };

	networks_are_identified(&client).await?;
	publish(services)?;
	named_network_is_empty(&client).await?;
	only_a_federated_get_is_unlimited(&client).await?;
	choice_is_sent_on(&client).await
}

/// The server identifies each network by its bridge and its network ID.
///
/// Two bridges naming one network differ in it, even where one bridge's ID
/// holds the separator. Whatever a bridge sends in the field is replaced, and
/// an instance without a network has none. The rest of the metadata is served
/// as the bridges sent it, unless it nests too deep to be read or its instances
/// are no list, which counts as no answer.
#[tracing::instrument(level = "debug", skip_all)]
async fn networks_are_identified(client: &Client<'_>) -> Result {
	let first = json!({
		"x-protocol": 42,
		"instances": [
			{ "network_id": "libera", "desc": "Libera", "fields": {}, "x-instance": [1] },
			{ "network_id": "b|libera", "desc": "Bar", "fields": {}, "instance_id": "forged" },
			{ "desc": "Nameless", "fields": {}, "instance_id": "forged" },
		],
	});

	let second = json!({
		"instances": [{ "network_id": "libera", "desc": "Libera again", "fields": {} }],
	});

	let bare = json!({ "x-protocol": 42, "instances": [] });
	let nested = (0..200).fold(json!(null), |inner, _| json!([inner]));
	let deep = json!({ "x-nested": nested, "instances": [{ "instance_id": "forged" }] });
	let unlisted = json!({ "instances": { "instance_id": "forged" } });
	let metadata = |protocol: &str, document: &Value| {
		let document = document.clone();
		let path = format!("/_matrix/app/v1/thirdparty/protocol/{protocol}");

		Router::new().route(&path, get(move || ready(Json(document))))
	};

	let bridge = |id, sender_localpart| Bridge {
		id,
		token: id,
		sender_localpart,
		users: None,
		aliases: None,
	};

	let several = metadata("irc", &second)
		.merge(metadata("bare", &bare))
		.merge(metadata("deep", &deep))
		.merge(metadata("unlisted", &unlisted));

	let a = bridge("a", "a_bot");
	let b = bridge("a|b", "b_bot");
	let _a = declare(client.services, &a, &["irc"], metadata("irc", &first)).await?;
	let _b = declare(client.services, &b, &["irc", "bare", "deep", "unlisted"], several).await?;

	let irc = json!({
		"x-protocol": 42,
		"instances": [
			{
				"network_id": "libera",
				"desc": "Libera",
				"fields": {},
				"x-instance": [1],
				"instance_id": "a|libera",
			},
			{
				"network_id": "b|libera",
				"desc": "Bar",
				"fields": {},
				"instance_id": "a|b|libera",
			},
			{ "desc": "Nameless", "fields": {} },
			{
				"network_id": "libera",
				"desc": "Libera again",
				"fields": {},
				"instance_id": "a%7Cb|libera",
			},
		],
	});

	for (path, expected) in [
		("protocols", json!({ "irc": irc, "bare": bare })),
		("protocol/irc", irc.clone()),
		("protocol/bare", bare.clone()),
	] {
		let url = client.url(&format!("thirdparty/{path}"));
		let reply = client
			.request(Method::GET, &url, &json!({}))
			.await?;

		let served: Value = serde_json::from_str(&answered(reply, StatusCode::OK).await?)?;

		assert_eq!(served, expected, "{path}");
	}

	for protocol in ["deep", "unlisted"] {
		let url = client.url(&format!("thirdparty/protocol/{protocol}"));
		let reply = client
			.request(Method::GET, &url, &json!({}))
			.await?;

		answered(reply, StatusCode::NOT_FOUND).await?;
	}

	Ok(())
}

/// Lists more rooms in the directory than one page holds.
///
/// A listed room need not exist, so each is its directory row alone.
fn publish(services: &Services) -> Result {
	(0..PUBLISHED).try_for_each(|n| {
		let room_id = RoomId::parse(format!("!listed{n}:localhost"))?;

		services.directory.set_public(&room_id, None);

		Ok(())
	})
}

/// A bridge's network lists no room, and every other choice lists them all.
///
/// The client's search and both federated forms agree, for a network a bridge
/// declares and for one nobody does.
#[tracing::instrument(level = "debug", skip_all)]
async fn named_network_is_empty(client: &Client<'_>) -> Result {
	let named = |id: &str| {
		let chosen = json!({ "limit": 200, "third_party_instance_id": id });

		(RoomNetwork::ThirdParty(id.to_owned()), chosen, 0)
	};

	for (network, chosen, listed) in [
		(RoomNetwork::Matrix, json!({ "limit": 200 }), PUBLISHED),
		(
			RoomNetwork::All,
			json!({ "limit": 200, "include_all_networks": true }),
			PUBLISHED,
		),
		named("a|libera"),
		named("unheard|of"),
	] {
		let searched = client.post("publicRooms", &chosen).await?;
		let query = ListRequest {
			limit: Some(uint!(200)),
			since: None,
			room_network: network.clone(),
		};

		let filtered = SearchRequest {
			limit: Some(uint!(200)),
			room_network: network,
			..Default::default()
		};

		let expected = (listed, None, None, Some(listed.into()));

		assert_eq!(page(&searched), expected, "client search: {chosen}");
		assert_eq!(federated(client, query).await?, expected, "federated GET: {chosen}");
		assert_eq!(federated(client, filtered).await?, expected, "federated POST: {chosen}");
	}

	Ok(())
}

/// Another server's `GET` that names no limit is given the whole directory.
///
/// Zero is no limit as well, and a named limit is kept. Going back, a page
/// ends where the one before it began, whatever the limit. A page that ends the
/// list names no next one, however full it is. The federated `POST` and both
/// client forms go on giving a page.
#[tracing::instrument(level = "debug", skip_all)]
async fn only_a_federated_get_is_unlimited(client: &Client<'_>) -> Result {
	let total = Some(PUBLISHED.into());
	let paged: Page = (100, None, Some("n100".into()), total.clone());
	let whole: Page = (PUBLISHED, None, None, total.clone());
	let ask = |limit, since: Option<&str>| ListRequest {
		limit,
		since: since.map(ToOwned::to_owned),
		room_network: RoomNetwork::Matrix,
	};

	for (limit, since, expected) in [
		(None, None, whole.clone()),
		(Some(uint!(0)), None, whole),
		(Some(uint!(10)), None, (10, None, Some("n10".into()), total.clone())),
		(None, Some("n100"), (1, Some("p100".into()), None, total.clone())),
		(None, Some("p100"), paged.clone()),
		(Some(uint!(0)), Some("p100"), paged.clone()),
		(Some(uint!(200)), Some("p100"), paged.clone()),
		(
			Some(uint!(10)),
			Some("p100"),
			(10, Some("p90".into()), Some("n100".into()), total.clone()),
		),
		(Some(uint!(101)), None, (PUBLISHED, None, None, total.clone())),
		(Some(uint!(1)), Some("n100"), (1, Some("p100".into()), None, total.clone())),
		(Some(uint!(1)), Some("n101"), (0, Some("p101".into()), None, total.clone())),
	] {
		let found = federated(client, ask(limit, since)).await?;

		assert_eq!(found, expected, "federated GET: {limit:?} {since:?}");
	}

	let filtered = SearchRequest::default();

	assert_eq!(federated(client, filtered).await?, paged, "federated POST");

	let searched = client.post("publicRooms", &json!({})).await?;

	assert_eq!(page(&searched), paged, "client search");

	let searched = client
		.post("publicRooms", &json!({ "limit": PUBLISHED }))
		.await?;

	assert_eq!(page(&searched), (PUBLISHED, None, None, total), "client search, full page");

	let url = client.url("publicRooms");
	let listed = client
		.request(Method::GET, &url, &json!({}))
		.await?;

	let listed = answered(listed, StatusCode::OK).await?;

	assert_eq!(page(&serde_json::from_str(&listed)?), paged, "client list");

	Ok(())
}

/// A search on another server asks it for the network the client chose.
///
/// The peer's copy of the search holds that choice and nothing else, so a
/// client that chose none sends neither parameter.
#[tracing::instrument(level = "debug", skip_all)]
async fn choice_is_sent_on(client: &Client<'_>) -> Result {
	let listener = TcpListener::bind(("127.0.0.1", 0))?;
	let peer = server_name(&listener)?;
	let (tx, mut searches) = unbounded_channel();
	let search = move |Json(search): Json<Value>| {
		tx.send(search).ok();

		ready(Json(json!({ "chunk": [] })))
	};

	let app = Router::new().route("/_matrix/federation/v1/publicRooms", post(search));
	let _peer = serve(client.services, listener, app).await?;

	for chosen in [
		json!({ "third_party_instance_id": "theirs|libera" }),
		json!({ "include_all_networks": true }),
		json!({}),
	] {
		client
			.post(&format!("publicRooms?server={peer}"), &chosen)
			.await?;

		assert_eq!(searches.recv().await, Some(chosen));
	}

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn federated<T>(client: &Client<'_>, request: T) -> Result<Page>
where
	T: OutgoingRequest<Authentication = ServerSignatures, PathBuilder = SinglePath>,
{
	let (status, body) = send(client.services, client.base, request).await?;

	assert_eq!(status, 200, "{body}");

	Ok(page(&serde_json::from_str(&body)?))
}

fn page(body: &Value) -> Page {
	let sent = |name: &str| body.get(name).cloned();

	(
		body["chunk"]
			.as_array()
			.expect("a page has a list of rooms")
			.len(),
		sent("prev_batch"),
		sent("next_batch"),
		sent("total_room_count_estimate"),
	)
}
