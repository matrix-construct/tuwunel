//! An antispam receiver the antispam boot test controls.
//!
//! One plain-HTTP stub serves every configured receiver, each under its own
//! first path segment. It records each request and answers it from a script
//! the test queues for that receiver, allowing when the script is empty, so a
//! case can deny, fault, redirect or hold one ask.

use std::{
	collections::{BTreeMap, VecDeque},
	future::ready,
	io,
	net::TcpListener,
	sync::{
		Arc, Mutex,
		atomic::{AtomicUsize, Ordering},
	},
	time::Duration,
};

use axum::{
	Json, Router,
	body::Bytes,
	extract::State,
	http::{
		HeaderMap, Method, StatusCode, Uri,
		header::{AUTHORIZATION, CONTENT_TYPE, HeaderName, LOCATION},
	},
	response::{IntoResponse, Response},
};
use axum_server::from_tcp;
use serde_json::{Value, from_slice, json};
use tokio::{sync::Notify, task::JoinSet};
use tuwunel_core::{Err, Result, err, implement, itertools::Itertools};
use tuwunel_service::Services;

use super::client::poll_until;

/// Owns the task serving the stub; dropping it aborts the listener task.
pub(crate) type Stub = JoinSet<io::Result<()>>;

/// Values queued per receiver, oldest first.
type Queues<T> = Mutex<BTreeMap<String, VecDeque<T>>>;

/// How long a case waits for a request it expects.
const WAIT: Duration = Duration::from_secs(2);

/// The receivers' requests and scripted answers, by receiver.
///
/// A receiver is the request path's first segment. A parked answer signals
/// `arrived` and waits for `release`.
pub(crate) struct Receivers {
	asked: Queues<Asked>,
	scripts: Queues<Answer>,
	arrivals: AtomicUsize,
	pub(crate) arrived: Notify,
	pub(crate) release: Notify,
}

/// One request as a receiver saw it.
///
/// A body that is not JSON is kept as `null`.
pub(crate) struct Asked {
	/// Its place among every receiver's requests, counted from zero.
	pub(crate) arrival: usize,
	pub(crate) method: Method,
	pub(crate) path: String,
	pub(crate) authorization: Option<String>,
	pub(crate) content_type: Option<String>,
	pub(crate) body: Value,
}

/// A receiver's scripted answer to its next request.
///
/// A receiver with no answer queued allows.
pub(crate) enum Answer {
	/// A status with a JSON body.
	Json(StatusCode, Value),

	/// A temporary redirect to another path on the stub.
	Redirect(&'static str),

	/// Held until the test releases it, then allowed.
	Park,
}

/// Serves the receivers on the listener, from the server's runtime.
///
/// The stub answers until the caller drops the returned set.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn serve(
	services: &Services,
	listener: TcpListener,
) -> Result<(Arc<Receivers>, Stub)> {
	let receivers = Arc::new(Receivers {
		asked: Mutex::default(),
		scripts: Mutex::default(),
		arrivals: AtomicUsize::default(),
		arrived: Notify::new(),
		release: Notify::new(),
	});

	let app = Router::new()
		.fallback(answer)
		.with_state(Arc::clone(&receivers));

	listener.set_nonblocking(true)?;

	let serving = from_tcp(listener)?.serve(app.into_make_service());
	let mut stub = Stub::new(); // The set aborts the stub when the exercise exits.

	stub.spawn_on(serving, services.server.runtime());

	Ok((receivers, stub))
}

/// Queues the receiver's answer to its next request.
///
/// Answers queued for one receiver are used in the order they were queued.
#[implement(Receivers)]
pub(crate) fn script(&self, receiver: &str, answer: Answer) {
	push(&self.scripts, receiver, answer);
}

/// Waits up to `WAIT` for the receiver's oldest unread request.
///
/// Each receiver has its own queue, so another receiver's requests never
/// reorder a case; their order across receivers is in `arrival`.
///
/// # Errors
///
/// The receiver was not asked within `WAIT`.
#[implement(Receivers)]
pub(crate) async fn next(&self, receiver: &str) -> Result<Asked> {
	poll_until(WAIT, || ready(self.waiting(receiver))).await;
	pop(&self.asked, receiver).ok_or_else(|| err!("receiver {receiver} was not asked"))
}

#[implement(Receivers)]
fn waiting(&self, receiver: &str) -> bool {
	self.asked
		.lock()
		.expect("asked")
		.get(receiver)
		.is_some_and(|asked| !asked.is_empty())
}

/// Checks for unread requests and reports their paths.
///
/// Each case checks once its own request returns, so a request it did not
/// expect fails that case.
#[implement(Receivers)]
pub(crate) fn quiet(&self) -> Result {
	let asked = self.asked.lock().expect("asked");
	let unread = asked
		.values()
		.flatten()
		.map(|asked| asked.path.as_str())
		.join(", ");

	if !unread.is_empty() {
		return Err!("unread requests: {unread}");
	}

	Ok(())
}

/// Records the request, then answers it as its receiver's script says.
///
/// The request is recorded before a parked answer waits, so a case reads it
/// while the seat that sent it is still held.
#[tracing::instrument(level = "debug", skip_all)]
async fn answer(
	State(receivers): State<Arc<Receivers>>,
	method: Method,
	uri: Uri,
	headers: HeaderMap,
	body: Bytes,
) -> Response {
	let path = uri.path().to_owned();
	let receiver = path
		.trim_start_matches('/')
		.split('/')
		.next()
		.unwrap_or_default()
		.to_owned();

	let header = |name: HeaderName| {
		headers
			.get(name)
			.and_then(|value| value.to_str().ok())
			.map(ToOwned::to_owned)
	};

	let asked = Asked {
		arrival: receivers.arrivals.fetch_add(1, Ordering::Relaxed),
		method,
		path,
		authorization: header(AUTHORIZATION),
		content_type: header(CONTENT_TYPE),
		body: from_slice(&body).unwrap_or(Value::Null),
	};

	push(&receivers.asked, &receiver, asked);

	match pop(&receivers.scripts, &receiver) {
		| None => allow(),
		| Some(Answer::Json(status, body)) => (status, Json(body)).into_response(),
		| Some(Answer::Redirect(location)) =>
			(StatusCode::TEMPORARY_REDIRECT, [(LOCATION, location)]).into_response(),
		| Some(Answer::Park) => {
			receivers.arrived.notify_one();
			receivers.release.notified().await;

			allow()
		},
	}
}

fn push<T>(queues: &Queues<T>, receiver: &str, value: T) {
	queues
		.lock()
		.expect("queues")
		.entry(receiver.to_owned())
		.or_default()
		.push_back(value);
}

fn pop<T>(queues: &Queues<T>, receiver: &str) -> Option<T> {
	queues
		.lock()
		.expect("queues")
		.get_mut(receiver)
		.and_then(VecDeque::pop_front)
}

fn allow() -> Response { (StatusCode::OK, Json(json!({}))).into_response() }
