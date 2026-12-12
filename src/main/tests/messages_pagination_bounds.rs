#![cfg(test)]

use std::{fs::remove_dir_all, net::TcpListener};

use futures::future::join;
use reqwest::{Response, StatusCode, Url};
use serde_json::{Value, json};
use tuwunel::{Args, Runtime, Server, async_run, async_start, async_stop};
use tuwunel_core::{
	Result,
	ruma::{EventId, OwnedEventId, OwnedRoomId, RoomId},
};
use tuwunel_matrix::{
	PduId,
	pdu::{PduCount, RawPduId},
};
use tuwunel_service::Services;

use self::{
	client::{Client, accepted, field, register, wait_until_ready},
	sync::joined_room,
};

mod client;
mod sliding_sync;

#[path = "client/get.rs"]
mod get;

#[path = "client/sync.rs"]
mod sync;

type Query<'a> = &'a [(&'a str, &'a str)];

const ACCESS_TOKEN: &str = "messages-pagination-bounds-test-access-token";
const MESSAGE: &str = "m.room.message";
const MESSAGE_FILTER: &str = r#"{"types":["m.room.message"]}"#;
const EMPTY_FILTER: &str = r#"{"types":["com.example.never"]}"#;
const TIMELINE_FILTER: &str = r#"{"room":{"timeline":{"limit":1}}}"#;

/// Pin the token positions of `/rooms/{roomId}/messages` pagination.
///
/// A token names the position just after its count (MSC4492), and room events
/// occupy sparse positions in a global stream, so a `to` token can name a
/// position this room has no event at. The cases drive real HTTP pagination
/// from tokens `/messages`, `/context`, `/relations` and `/sync` mint and
/// assert which events each page serves and the token it mints; one checks
/// that a malformed token is refused.
#[test]
fn messages_respect_pagination_bounds() -> Result {
	let listener = TcpListener::bind(("127.0.0.1", 0))?;
	let port = listener.local_addr()?.port();
	let db_path = Args::test_database_path("pagination-bounds");
	let args = Args::default_test(&["fresh", "cleanup"])
		.with_database_path(&db_path)
		.with_loopback_listener(port)
		.with_option("listening=true");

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
	remove_dir_all(&db_path).ok();

	result
}

async fn exercise(services: &Services, base: &str) -> Result {
	wait_until_ready(services, base).await?;
	register(services, "pagination", ACCESS_TOKEN).await?;

	invalid_tokens(services, base).await?;
	global_bounds(services, base).await?;
	filtered_bounds(services, base).await?;
	backfilled_bounds(services, base).await?;
	context_bounds(services, base).await?;
	relations_bounds(services, base).await?;
	sync_prev_batch_bounds(services, base).await
}

async fn fixture<'a>(services: &'a Services, base: &'a str) -> Result<(Client<'a>, OwnedRoomId)> {
	let client = Client { services, base, token: ACCESS_TOKEN };
	let room = client
		.create_room(&json!({
			"preset": "private_chat",
			"initial_state": [{
				"type": "m.room.history_visibility",
				"state_key": "",
				"content": {"history_visibility": "world_readable"},
			}],
		}))
		.await?;

	Ok((client, room))
}

async fn global_bounds(services: &Services, base: &str) -> Result {
	let (client, room) = fixture(services, base).await?;
	let other = client
		.create_room(&json!({"preset": "private_chat"}))
		.await?;

	let first = send(&client, &room, MESSAGE, "first").await?;

	send(&client, &other, MESSAGE, "gap-one").await?;
	let low = sync_token(&client).await?;
	let middle = send(&client, &room, MESSAGE, "middle").await?;

	send(&client, &other, MESSAGE, "gap-two").await?;
	let high = sync_token(&client).await?;
	let last = send(&client, &room, MESSAGE, "last").await?;

	assert!(first.1.parse::<i64>()? < low.parse::<i64>()?);
	assert!(low.parse::<i64>()? < middle.1.parse::<i64>()?);
	assert!(middle.1.parse::<i64>()? < high.parse::<i64>()?);
	assert!(high.parse::<i64>()? < last.1.parse::<i64>()?);

	// A sync position can fall between this room's events. Neither direction
	// may continue until it happens to find an event with that exact count.
	let last_id = last.0.as_str();
	let middle_id = middle.0.as_str();
	let before_middle = before(&middle.1);

	for (dir, from, to, expected, end) in [
		("b", &last.1, &low, vec![last_id, middle_id], &before_middle),
		("f", &first.1, &high, vec![middle_id], &middle.1),
		("b", &high, &low, vec![middle_id], &before_middle),
		("f", &low, &high, vec![middle_id], &middle.1),
	] {
		let query: Query<'_> = &[
			("dir", dir),
			("from", from),
			("to", to),
			("filter", MESSAGE_FILTER),
			("limit", "100"),
		];

		let served = page(&client, &room, query).await?;

		assert_page(&served, &expected, Some(end));
	}

	// A backward page serves the event at `from` and stops above the event at
	// `to`; a forward page starts above `from` and serves the event at `to`.
	for (dir, from, to, expected, end) in [
		("b", &last.1, &middle.1, vec![last_id], Some(before(&last.1))),
		("f", &first.1, &middle.1, vec![middle_id], Some(middle.1.clone())),
		("b", &middle.1, &middle.1, vec![], None),
		("f", &middle.1, &middle.1, vec![], None),
		("b", &first.1, &high, vec![], None),
		("f", &last.1, &low, vec![], None),
	] {
		let served = bounded(&client, &room, dir, from, to).await?;

		assert_page(&served, &expected, end.as_deref());
	}

	// `next_batch` names the position after the newest event, so a backward page
	// from it serves that event.
	let newest = sync_token(&client).await?;

	assert_step(&client, &room, "b", &newest, &last.0, &before(&last.1)).await
}

/// The token for the position just before an event at `count`.
///
/// A token names the position just after its count (MSC4492), so the one
/// before an event is its count's signed predecessor.
fn before(count: &str) -> String {
	let count: i64 = count.parse().expect("count token");

	count.saturating_sub(1).to_string()
}

#[tracing::instrument(level = "debug", skip_all)]
async fn bounded(
	client: &Client<'_>,
	room: &RoomId,
	dir: &str,
	from: &str,
	to: &str,
) -> Result<Value> {
	let query = [("dir", dir), ("from", from), ("to", to), ("filter", MESSAGE_FILTER)];

	page(client, room, &query).await
}

/// Page one message from `from` and assert the event served and `end` minted.
///
/// The page is filtered to messages, so room state between them is skipped.
#[tracing::instrument(level = "debug", skip_all)]
async fn assert_step(
	client: &Client<'_>,
	room: &RoomId,
	dir: &str,
	from: &str,
	expected: &EventId,
	end: &str,
) -> Result {
	let query = [("dir", dir), ("from", from), ("filter", MESSAGE_FILTER), ("limit", "1")];
	let step = page(client, room, &query).await?;

	assert_page(&step, &[expected.as_str()], Some(end));

	Ok(())
}

async fn filtered_bounds(services: &Services, base: &str) -> Result {
	let (client, room) = fixture(services, base).await?;
	let other = client
		.create_room(&json!({"preset": "private_chat"}))
		.await?;

	send(&client, &room, MESSAGE, "before-bound").await?;
	send(&client, &other, MESSAGE, "low-gap").await?;
	let low = sync_token(&client).await?;

	send(&client, &room, "com.example.pagination", "filtered-event").await?;
	let visible = send(&client, &room, MESSAGE, "visible-event").await?;

	send(&client, &other, MESSAGE, "high-gap").await?;
	let high = sync_token(&client).await?;

	send(&client, &room, MESSAGE, "after-bound").await?;

	let before_visible = before(&visible.1);

	for (dir, from, to, end) in
		[("b", &high, &low, &before_visible), ("f", &low, &high, &visible.1)]
	{
		let partial = page(&client, &room, &[
			("dir", dir),
			("from", from),
			("to", to),
			("filter", MESSAGE_FILTER),
			("limit", "100"),
		])
		.await?;

		assert_page(&partial, &[visible.0.as_str()], Some(end));

		let empty = page(&client, &room, &[
			("dir", dir),
			("from", from),
			("to", to),
			("filter", EMPTY_FILTER),
			("limit", "100"),
		])
		.await?;

		assert_page(&empty, &[], None);
	}

	let limited = page(&client, &room, &[
		("dir", "b"),
		("from", &high),
		("to", &low),
		("filter", MESSAGE_FILTER),
		("limit", "1"),
	])
	.await?;

	assert_page(&limited, &[visible.0.as_str()], Some(&before_visible));

	let remainder = page(&client, &room, &[
		("dir", "b"),
		("from", field(&limited, "end")?),
		("to", &low),
		("filter", MESSAGE_FILTER),
		("limit", "1"),
	])
	.await?;

	assert_page(&remainder, &[], None);

	Ok(())
}

async fn invalid_tokens(services: &Services, base: &str) -> Result {
	let (client, room) = fixture(services, base).await?;
	let mut failures = Vec::new();

	for dir in ["b", "f"] {
		for name in ["from", "to"] {
			// Ruma's compatibility parser treats empty optional tokens as omitted.
			let response = messages(&client, &room, &[("dir", dir), (name, "")]).await?;

			assert_eq!(response.status(), StatusCode::OK);

			for token in
				[" ", "not-a-token", "1.5", "9223372036854775808", "-9223372036854775809"]
			{
				let response = messages(&client, &room, &[("dir", dir), (name, token)]).await?;
				let status = response.status();
				let body: Value = response.json().await?;

				if status != StatusCode::BAD_REQUEST || body["errcode"] != "M_INVALID_PARAM" {
					failures.push((dir, name, token, status, body["errcode"].clone()));
				}
			}
		}
	}

	assert!(
		failures.is_empty(),
		"malformed tokens must return 400 M_INVALID_PARAM: {failures:?}"
	);

	Ok(())
}

async fn backfilled_bounds(services: &Services, base: &str) -> Result {
	let (client, room) = fixture(services, base).await?;
	let first = send(&client, &room, MESSAGE, "oldest").await?;
	let middle = send(&client, &room, MESSAGE, "older").await?;
	let last = send(&client, &room, MESSAGE, "old").await?;
	let parent = send(&client, &room, MESSAGE, "backfilled-parent").await?;
	let child = relate(&client, &room, &parent.0, "backfilled-child").await?;

	for (event, count) in [(&first.0, -50), (&middle.0, -30), (&last.0, -10)] {
		move_to_backfilled_position(services, &room, event, count).await?;
	}

	services.clear_cache().await;

	// The events sit at -50, -30 and -10, so a bound of -40 or -20 names a
	// position no event occupies while -30 lands on one.
	let backward = page(&client, &room, &[
		("dir", "b"),
		("from", "0"),
		("to", "-40"),
		("filter", MESSAGE_FILTER),
	])
	.await?;

	assert_page(&backward, &[last.0.as_str(), middle.0.as_str()], Some("-31"));

	let forward = page(&client, &room, &[
		("dir", "f"),
		("from", "-60"),
		("to", "-20"),
		("filter", MESSAGE_FILTER),
	])
	.await?;

	assert_page(&forward, &[first.0.as_str(), middle.0.as_str()], Some("-30"));

	for (dir, from, expected, end) in [
		("b", "0", vec![last.0.as_str()], "-11"),
		("f", "-60", vec![first.0.as_str(), middle.0.as_str()], "-30"),
	] {
		let served = bounded(&client, &room, dir, from, "-30").await?;

		assert_page(&served, &expected, Some(end));
	}

	// The context of a backfilled event mints tokens on either side of it.
	let middle_context = context(&client, &room, &middle.0, 0).await?;

	assert_eq!(field(&middle_context, "start")?, "-31", "{middle_context}");
	assert_eq!(field(&middle_context, "end")?, "-30", "{middle_context}");

	for (dir, token, expected, end) in [
		("b", "end", &middle.0, "-31"),
		("b", "start", &first.0, "-51"),
		("f", "end", &last.0, "-10"),
	] {
		assert_step(&client, &room, dir, field(&middle_context, token)?, expected, end).await?;
	}

	// Only normal counts are indexed, so a backfilled bound precedes every child.
	let child_id = child.0.as_str();
	let end = field(&middle_context, "end")?;

	for (dir, from, expected) in
		[("b", end, &[][..]), ("f", end, &[child_id][..]), ("b", "-1", &[][..])]
	{
		let served =
			relations(&client, &room, &parent.0, &[("dir", dir), ("from", from)]).await?;

		assert_eq!(chunk(&served), expected, "{served}");
		assert_eq!(served.get("next_batch").is_some(), !expected.is_empty(), "{served}");
	}

	Ok(())
}

/// Re-key validated events to exercise stored backfill ordering without a
/// remote server.
///
/// Both the timeline row and the event-id mapping move to the new backfilled
/// position, so the old identifier no longer resolves once this returns.
/// Callers clear the service cache before reading the events back.
async fn move_to_backfilled_position(
	services: &Services,
	room: &RoomId,
	event: &EventId,
	count: i64,
) -> Result {
	let old = services.timeline.get_pdu_id(event).await?;
	let new: RawPduId = PduId {
		shortroomid: services.short.get_shortroomid(room).await?,
		count: PduCount::Backfilled(count),
	}
	.into();

	let pduid_pdu = services.db.get("pduid_pdu")?;
	let stored = pduid_pdu.get(&old).await?;

	pduid_pdu.insert(&new, stored.as_ref());
	pduid_pdu.remove(&old);
	services
		.db
		.get("eventid_pduid")?
		.insert(event.as_bytes(), new);

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn context(
	client: &Client<'_>,
	room: &RoomId,
	event: &EventId,
	limit: u8,
) -> Result<Value> {
	client
		.get(&format!("rooms/{room}/context/{event}?limit={limit}"))
		.await
}

async fn context_bounds(services: &Services, base: &str) -> Result {
	let (client, room) = fixture(services, base).await?;
	let earlier = send(&client, &room, MESSAGE, "context-earlier").await?;
	let anchor = send(&client, &room, MESSAGE, "context-anchor").await?;
	let later = send(&client, &room, MESSAGE, "context-later").await?;

	// With no events around it, both tokens fall back to the anchor's sides.
	let bare = context(&client, &room, &anchor.0, 0).await?;

	assert_eq!(field(&bare, "start")?, before(&anchor.1), "{bare}");
	assert_eq!(field(&bare, "end")?, anchor.1, "{bare}");

	for (dir, token, expected, end) in [
		("f", "end", &later.0, later.1.clone()),
		("b", "end", &anchor.0, before(&anchor.1)),
		("b", "start", &earlier.0, before(&earlier.1)),
	] {
		assert_step(&client, &room, dir, field(&bare, token)?, expected, &end).await?;
	}

	let around = context(&client, &room, &anchor.0, 2).await?;

	assert_eq!(field(&around, "start")?, before(&earlier.1), "{around}");
	assert_eq!(field(&around, "end")?, later.1, "{around}");

	Ok(())
}

async fn relations_bounds(services: &Services, base: &str) -> Result {
	let (client, room) = fixture(services, base).await?;
	let parent = send(&client, &room, MESSAGE, "relations-parent").await?;
	let first = relate(&client, &room, &parent.0, "relations-first").await?;
	let second = relate(&client, &room, &parent.0, "relations-second").await?;
	let third = relate(&client, &room, &parent.0, "relations-third").await?;

	let from_second =
		relations(&client, &room, &parent.0, &[("dir", "b"), ("from", &second.1)]).await?;

	assert_eq!(chunk(&from_second), [second.0.as_str(), first.0.as_str()], "{from_second}");

	let newest = relations(&client, &room, &parent.0, &[("dir", "b"), ("limit", "1")]).await?;
	let next_batch = field(&newest, "next_batch")?;

	assert_eq!(chunk(&newest), [third.0.as_str()], "{newest}");
	assert_eq!(next_batch, before(&third.1), "{newest}");
	assert_eq!(field(&newest, "prev_batch")?, third.1, "{newest}");

	let query = [("dir", "b"), ("from", next_batch), ("limit", "1")];
	let older = relations(&client, &room, &parent.0, &query).await?;

	assert_eq!(chunk(&older), [second.0.as_str()], "{older}");

	let to_second =
		relations(&client, &room, &parent.0, &[("dir", "f"), ("to", &second.1)]).await?;

	assert_eq!(chunk(&to_second), [first.0.as_str(), second.0.as_str()], "{to_second}");
	assert_eq!(field(&to_second, "prev_batch")?, before(&first.1), "{to_second}");

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn relate(
	client: &Client<'_>,
	room: &RoomId,
	parent: &EventId,
	txn: &str,
) -> Result<(OwnedEventId, String)> {
	let content = json!({
		"msgtype": "m.text",
		"body": txn,
		"m.relates_to": {"rel_type": "m.reference", "event_id": parent},
	});

	put(client, room, MESSAGE, txn, &content).await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn put(
	client: &Client<'_>,
	room: &RoomId,
	kind: &str,
	txn: &str,
	content: &Value,
) -> Result<(OwnedEventId, String)> {
	let response: Value = client
		.services
		.client
		.clients
		.default
		.put(client.url(&format!("rooms/{room}/send/{kind}/{txn}")))
		.bearer_auth(client.token)
		.json(content)
		.send()
		.await?
		.error_for_status()?
		.json()
		.await?;

	let event: OwnedEventId = field(&response, "event_id")?.try_into()?;
	let count = client
		.services
		.timeline
		.get_pdu_id(&event)
		.await?
		.pdu_count();

	Ok((event, count.to_string()))
}

#[tracing::instrument(level = "debug", skip_all)]
async fn relations(
	client: &Client<'_>,
	room: &RoomId,
	parent: &EventId,
	query: &[(&str, &str)],
) -> Result<Value> {
	let path = format!("rooms/{room}/relations/{parent}");
	let url = Url::parse_with_params(&client.client_url("v1/", &path), query)?;
	let response = client.get_url(url.as_str()).await?;

	accepted(response).await
}

async fn sync_prev_batch_bounds(services: &Services, base: &str) -> Result {
	let (client, room) = fixture(services, base).await?;
	let room_id = room.as_str();

	send(&client, &room, MESSAGE, "prev-batch-first").await?;
	let second = send(&client, &room, MESSAGE, "prev-batch-second").await?;
	let third = send(&client, &room, MESSAGE, "prev-batch-third").await?;

	let full = sync(&client, &[("timeout", "0"), ("filter", TIMELINE_FILTER)]).await?;

	let v3 = field(&joined_room(&full, &room)?["timeline"], "prev_batch")?;

	let subscription = json!({
		"conn_id": "prev-batch",
		"room_subscriptions": {room_id: {"timeline_limit": 1, "required_state": []}}
	});

	let sliding = client
		.sliding_sync(None, 0, &subscription)
		.await?;

	let v5 = field(&sliding["rooms"][room_id], "prev_batch")?;

	// Each names the position before the one event the timeline kept.
	for prev_batch in [v3, v5] {
		assert_eq!(prev_batch, before(&third.1), "{full} {sliding}");
		assert_step(&client, &room, "b", prev_batch, &second.0, &before(&second.1)).await?;
	}

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn sync(client: &Client<'_>, query: &[(&str, &str)]) -> Result<Value> {
	Ok(client
		.services
		.client
		.clients
		.default
		.get(client.url("sync"))
		.bearer_auth(client.token)
		.query(query)
		.send()
		.await?
		.error_for_status()?
		.json()
		.await?)
}

async fn send(
	client: &Client<'_>,
	room: &RoomId,
	kind: &str,
	txn: &str,
) -> Result<(OwnedEventId, String)> {
	put(client, room, kind, txn, &json!({"msgtype": "m.text", "body": txn})).await
}

async fn sync_token(client: &Client<'_>) -> Result<String> {
	let response = sync(client, &[("timeout", "0")]).await?;

	Ok(field(&response, "next_batch")?.to_owned())
}

async fn messages(
	client: &Client<'_>,
	room: &RoomId,
	query: &[(&str, &str)],
) -> Result<Response> {
	Ok(client
		.services
		.client
		.clients
		.default
		.get(client.url(&format!("rooms/{room}/messages")))
		.bearer_auth(client.token)
		.query(query)
		.send()
		.await?)
}

async fn page(client: &Client<'_>, room: &RoomId, query: &[(&str, &str)]) -> Result<Value> {
	Ok(messages(client, room, query)
		.await?
		.error_for_status()?
		.json()
		.await?)
}

fn assert_page(page: &Value, expected: &[&str], end: Option<&str>) {
	assert_eq!(chunk(page), expected, "{page}");
	assert_eq!(page.get("end").and_then(Value::as_str), end, "{page}");
}

fn chunk(page: &Value) -> Vec<&str> {
	page["chunk"]
		.as_array()
		.expect("response chunk")
		.iter()
		.map(|event| event["event_id"].as_str().expect("event id"))
		.collect()
}
