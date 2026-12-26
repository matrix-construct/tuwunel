//! A stand-in bridge that is asked about users and logs what it is sent.
//!
//! Its gate lets a test hold an answer back and look at what the server does
//! meanwhile.

use std::{sync::Arc, time::Duration};

use axum::{
	Json, Router,
	extract::{Path, State},
	http::StatusCode,
	routing::{get, put},
};
use futures::future::pending;
use reqwest::Client as HttpClient;
use serde_json::{Value, json};
use tokio::{
	sync::{
		Mutex,
		mpsc::{UnboundedReceiver, UnboundedSender},
	},
	time::Instant,
};
use tuwunel_core::{
	Result, err,
	ruma::{OwnedUserId, UserId, api::appservice::Registration},
	utils::future::within,
};
use tuwunel_service::Services;

use super::{
	bridge::Bridge,
	expectation::expect_eq,
	plain_stub::{Stub, loopback, serve},
};

/// What a bridge is sent, in order, each with when it arrived.
///
/// A question, a user it created and an event are one entry each.
pub(super) type Log = UnboundedReceiver<(Instant, String)>;

/// Held by a test while the bridge must not answer a user query.
///
/// The query is logged before the bridge waits for it.
pub(super) type Gate = Arc<Mutex<()>>;

/// A bridge the server asks about users and tells of events.
///
/// It logs both. Without the means to create a user it never answers a question
/// about one.
#[derive(Clone)]
pub(super) struct StandIn {
	pub(super) log: UnboundedSender<(Instant, String)>,
	pub(super) creates: Option<Creates>,
}

/// How a bridge creates the user it is asked about.
///
/// It registers them at this URL with its own token, once the gate is free.
#[derive(Clone)]
pub(super) struct Creates {
	pub(super) http: HttpClient,
	pub(super) url: String,
	pub(super) token: &'static str,
	pub(super) gate: Gate,
}

/// How long a bridge may be sent nothing.
///
/// This exceeds the time the server waits for an unanswered user query.
const ENTRY: Duration = Duration::from_secs(15);

/// Registers a bridge that claims the names after its own, and serves it.
///
/// Its claims are exclusive. The bridge runs until the caller drops the returned
/// stub.
#[tracing::instrument(level = "debug", skip(services, token, stand_in))]
pub(super) async fn start(
	services: &Services,
	id: &str,
	token: &str,
	stand_in: StandIn,
) -> Result<Stub> {
	let (listener, origin) = loopback()?;
	let exclusive = true;
	let bridge = Bridge {
		id,
		token,
		sender_localpart: &format!("_{id}_bot"),
		users: Some(&format!("@_{id}_.*")),
		aliases: Some(&format!("#_{id}_.*")),
	};

	let registration = Registration {
		url: Some(origin),
		..bridge.registration(exclusive)
	};

	services
		.appservice
		.register_appservice(registration)
		.await?;

	let app = Router::new()
		.route("/_matrix/app/v1/users/{user_id}", get(answer_query))
		.route("/_matrix/app/v1/transactions/{txn_id}", put(take_events))
		.with_state(stand_in);

	serve(services, listener, app)
}

/// Asserts what the bridge is sent next, in this order.
///
/// Entries after them stay in the log.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn expect<const N: usize>(log: &mut Log, entries: [&str; N]) -> Result {
	for entry in entries {
		expect_eq("the bridge is sent", next(log).await?.1.as_str(), entry)?;
	}

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn next(log: &mut Log) -> Result<(Instant, String)> {
	within(ENTRY, log.recv(), "a bridge was sent nothing")
		.await?
		.ok_or_else(|| err!("the bridges are gone"))
}

#[tracing::instrument(level = "debug", skip_all)]
async fn answer_query(
	State(StandIn { log, creates }): State<StandIn>,
	Path(user_id): Path<OwnedUserId>,
) -> Result<Json<Value>, StatusCode> {
	let name = user_id.localpart();

	record(&log, format!("asked about {name}"));

	let Some(Creates { http, url, token, gate }) = creates else {
		return pending().await;
	};

	drop(gate.lock().await);

	let account = json!({ "type": "m.login.application_service", "username": name });
	let created = http
		.post(url)
		.bearer_auth(token)
		.json(&account)
		.send()
		.await
		.is_ok_and(|answer| answer.status().is_success());

	if !created {
		return Err(StatusCode::INTERNAL_SERVER_ERROR);
	}

	record(&log, format!("created {name}"));

	Ok(Json(json!({})))
}

#[tracing::instrument(level = "debug", skip_all)]
async fn take_events(
	State(StandIn { log, .. }): State<StandIn>,
	Json(transaction): Json<Value>,
) -> Json<Value> {
	transaction["events"]
		.as_array()
		.into_iter()
		.flatten()
		.filter_map(told)
		.for_each(|told| record(&log, told));

	Json(json!({}))
}

fn record(log: &UnboundedSender<(Instant, String)>, entry: String) {
	log.send((Instant::now(), entry)).ok();
}

fn told(event: &Value) -> Option<String> {
	match event["type"].as_str()? {
		| "m.room.message" => Some("message".to_owned()),
		| "m.room.member" => {
			let user_id = <&UserId>::try_from(event["state_key"].as_str()?).ok()?;
			let membership = event["content"]["membership"].as_str()?;

			Some(format!("{membership} of {}", user_id.localpart()))
		},
		| _ => None,
	}
}
