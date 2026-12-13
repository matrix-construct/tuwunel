use std::time::Duration;

use http::{HeaderMap, StatusCode, header::RETRY_AFTER};
use reqwest::Error as ReqwestError;
use tuwunel_core::{
	Result, debug_warn, err,
	error::error_chain,
	implement,
	utils::{string_from_bytes, time::parse_retry_after},
};
use url::Url;

use super::super::Service;
use crate::client::read_response_capped;

/// A push service's answer to one Web Push message.
///
/// The status decides what becomes of the subscription. The body is drained so
/// the connection can be reused, and logged only for a refusal.
#[derive(Clone, Copy, Debug)]
pub struct Answer {
	/// The push service's HTTP status.
	pub status: StatusCode,

	/// How long the push service asked the sender to wait, from `Retry-After`.
	pub retry_after: Option<Duration>,
}

/// Bounds the push service's answer body, which a refusal's log line carries.
///
/// A body over the cap is dropped unread; the status it came with still stands.
const ANSWER_LIMIT: usize = 16 * 1024;

/// Posts one encrypted Web Push message to a subscription's endpoint.
///
/// The endpoint is requested as stored, query string included, on the Web
/// Push client, which follows no redirect and speaks only HTTPS. Every header
/// is the caller's. The push service's answer is `Ok` whatever its status. The
/// whole exchange is bounded by `deadline`; a body still arriving then is
/// dropped, and the status it came with stands.
///
/// # Errors
///
/// An unparsable endpoint is `InvalidParam`; a destination the address checks
/// refuse is `Forbidden`; a transport failure is the client's error.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub async fn send_webpush(
	&self,
	url: &str,
	headers: HeaderMap,
	body: Vec<u8>,
	deadline: Duration,
) -> Result<Answer> {
	let endpoint = Url::parse(url)
		.map_err(|e| err!(Request(InvalidParam("Web Push endpoint is not a valid URL: {e}"))))?;

	let client = &self.services.client;

	client.check_url_host(&endpoint)?;

	// The host only, and errors without the URL: the endpoint's path and query
	// carry a subscription token.
	let host = endpoint.host_str();
	let unreachable = |e: &ReqwestError| {
		debug_warn!(host, chain = %error_chain(e), "Push service unreachable");
	};

	let response = client
		.webpush
		.post(endpoint.as_str())
		.headers(headers)
		.body(body)
		.timeout(deadline)
		.send()
		.await
		.map_err(ReqwestError::without_url)
		.inspect_err(unreachable)?;

	client.check_remote_addr(&response)?;

	let status = response.status();
	let retry_after = response
		.headers()
		.get(RETRY_AFTER)
		.and_then(parse_retry_after);

	// Draining the body returns the connection to the pool; past the cap it is
	// dropped instead, since the status has already decided.
	let body = read_response_capped(response, ANSWER_LIMIT)
		.await
		.ok();

	if !status.is_success() {
		let body = body.as_deref().map(string_from_bytes);

		debug_warn!(host, %status, ?body, "Push service refused a message");
	}

	Ok(Answer { status, retry_after })
}
