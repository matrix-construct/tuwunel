//! A TLS push service for the Web Push boot tests.
//!
//! It records every request it receives and answers each with the reply the
//! test last set, `201 Created` until then. It serves on the federation
//! stub's listener, so the server reaches it only under the stub's options.

use std::{convert::Infallible, net::TcpListener, time::Duration};

use axum::{
	Router,
	body::{Body, Bytes, to_bytes},
	extract::{Request, State},
	http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri, uri::PathAndQuery},
	response::IntoResponse,
};
use futures::stream::pending;
use tokio::sync::{
	mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
	watch::{Receiver, Sender, channel},
};
use tuwunel_core::{Result, err, implement, utils::future::within};
use tuwunel_service::Services;

use super::stub::{Stub, serve};

type Shared = (UnboundedSender<Captured>, Receiver<Reply>);

const TIMEOUT: Duration = Duration::from_secs(10);

/// A push service listening on a loopback port.
///
/// Dropping it stops the listener.
pub(crate) struct PushService {
	port: u16,
	reply: Sender<Reply>,
	captured: UnboundedReceiver<Captured>,
	_stub: Stub,
}

/// One request the push service received.
///
/// The handler records each request before replying, so the test can inspect
/// it as soon as the send returns.
pub(crate) struct Captured {
	pub(crate) method: Method,

	/// The request's URI, in absolute form when it came over HTTP/2.
	pub(crate) uri: Uri,

	pub(crate) headers: HeaderMap,
	pub(crate) body: Bytes,
}

#[derive(Clone)]
struct Reply {
	status: StatusCode,
	headers: HeaderMap,

	/// Whether the body is left unfinished after the status and headers.
	stalled: bool,
}

/// Starts a push service on the server's runtime.
///
/// It listens on an ephemeral loopback port and serves Complement's
/// self-signed certificate.
#[implement(PushService)]
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn start(services: &Services) -> Result<Self> {
	let listener = TcpListener::bind(("127.0.0.1", 0))?;
	let port = listener.local_addr()?.port();
	let (reply, replies) = channel(Reply {
		status: StatusCode::CREATED,
		headers: HeaderMap::new(),
		stalled: false,
	});

	let (recorder, captured) = unbounded_channel();
	let app = Router::new()
		.fallback(answer)
		.with_state((recorder, replies));

	let stub = serve(services, listener, app).await?;

	Ok(Self { port, reply, captured, _stub: stub })
}

/// The push service's URL for a path, which may carry a query.
///
/// The path starts with a slash.
#[implement(PushService)]
pub(crate) fn url(&self, path: &str) -> String {
	format!("https://127.0.0.1:{}{path}", self.port)
}

/// Sets the status and headers every later request is answered with.
///
/// The reply holds until the next call.
#[implement(PushService)]
pub(crate) fn reply<Headers>(&self, status: StatusCode, headers: Headers)
where
	Headers: IntoIterator<Item = (HeaderName, HeaderValue)>,
{
	let headers = headers.into_iter().collect();

	self.reply
		.send_replace(Reply { status, headers, stalled: false });
}

/// Answers every later request with `status` and a body that never finishes.
///
/// The status and headers go out at once, so only a sender reading the body
/// waits. The answer holds until the next call to `reply`.
#[implement(PushService)]
pub(crate) fn stall(&self, status: StatusCode) {
	self.reply.send_replace(Reply {
		status,
		headers: HeaderMap::new(),
		stalled: true,
	});
}

/// The next request received, waiting for it a while.
///
/// It fails after ten seconds without one, or once the listener has stopped.
#[implement(PushService)]
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn next(&mut self) -> Result<Captured> {
	within(TIMEOUT, self.captured.recv(), "the push service received nothing")
		.await?
		.ok_or_else(|| err!("the push service stopped"))
}

/// Whether no request has arrived since the last one taken.
///
/// A request that has arrived is taken off the record, so ask only where none
/// is expected.
#[implement(PushService)]
pub(crate) fn none_yet(&mut self) -> bool { self.captured.try_recv().is_err() }

impl Captured {
	/// The request's path and query, as sent.
	///
	/// A URI without a path gives the empty string.
	pub(crate) fn target(&self) -> &str {
		self.uri
			.path_and_query()
			.map_or("", PathAndQuery::as_str)
	}
}

#[tracing::instrument(level = "debug", skip_all)]
async fn answer(
	State((recorder, replies)): State<Shared>,
	request: Request,
) -> impl IntoResponse {
	let (parts, body) = request.into_parts();
	let body = to_bytes(body, usize::MAX)
		.await
		.unwrap_or_default();

	let captured = Captured {
		method: parts.method,
		uri: parts.uri,
		headers: parts.headers,
		body,
	};

	recorder.send(captured).ok();

	let Reply { status, headers, stalled } = replies.borrow().clone();
	let body = if stalled {
		Body::from_stream(pending::<Result<Bytes, Infallible>>())
	} else {
		Body::empty()
	};

	(status, headers, body)
}
