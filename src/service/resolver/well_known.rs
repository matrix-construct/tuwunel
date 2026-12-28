use std::time::{Duration, SystemTime};

use axum_extra::headers::{CacheControl, Expires, HeaderMapExt};
use http::{HeaderMap, StatusCode};
use ruma::ServerName;
use tuwunel_core::{
	Error, debug, debug_error, debug_info, debug_warn, implement, trace,
	utils::{
		rand::secs,
		time::{duration_since_epoch, now},
	},
};

use super::{
	DestString,
	cache::{CachedDest, MAX_LIFETIME, MIN_LIFETIME},
};
use crate::client::read_response_capped;

/// What a server's well-known file says about its delegation.
///
/// No delegation undoes one already known. A server that cannot tell does not.
#[derive(Debug)]
pub(super) enum WellKnown {
	/// The delegated name, and how long the answer may be kept.
	Delegated(DestString, Duration),

	/// The server answered, and names no delegate.
	Absent,

	/// The server could not tell: no answer, an unreadable one, or a status
	/// that asks to come back later.
	Unreachable,
}

// As much as MSC2499 allows.
const MAX_SIZE: usize = 51_200;

impl WellKnown {
	/// Whether a stored route of the server stands beside this answer.
	///
	/// An answer without a delegation contradicts only a route through one.
	pub(super) fn keeps(&self, dest: &ServerName, stored: &CachedDest) -> bool {
		match self {
			| Self::Delegated(..) => false,
			| Self::Absent => stored.host.as_str() == dest.as_str(),
			| Self::Unreachable => true,
		}
	}
}

/// Fetches the well-known file of a server.
///
/// A 429 or a 5xx counts as no answer, where the specification has any status
/// but 200 mean that there is no delegation: a site that is down for a moment
/// must not undo a delegation already known.
#[implement(super::Service)]
#[tracing::instrument(
	name = "well-known",
	level = "debug",
	ret(level = "debug"),
	skip(self)
)]
pub(super) async fn request_well_known(&self, dest: &str) -> WellKnown {
	trace!("Requesting well known for {dest}");
	let response = self
		.services
		.client
		.well_known
		.get(format!("https://{dest}/.well-known/matrix/server"))
		.send()
		.await;

	trace!("response: {response:?}");
	let response = match response {
		| Ok(response) => response,
		| Err(e) => {
			debug!(?e, "well-known request failed");
			return WellKnown::Unreachable;
		},
	};

	let status = response.status();

	if status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
		debug!(?status, "response asks to come back later");
		return WellKnown::Unreachable;
	}

	if status != StatusCode::OK {
		debug!(?status, "response not 200");
		return WellKnown::Absent;
	}

	let lifetime = lifetime(response.headers());
	let body = match read_response_capped(response, MAX_SIZE).await {
		| Ok(body) => body,
		| Err(e @ Error::ResponseTooLarge(..)) => {
			debug_warn!(?e, "well-known file is too large");
			return WellKnown::Absent;
		},
		| Err(e) => {
			debug_warn!(?e, "well-known response unreadable");
			return WellKnown::Unreachable;
		},
	};

	let text = String::from_utf8_lossy(&body);
	trace!("response text: {text:?}");

	let body: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();

	let m_server = body
		.get("m.server")
		.unwrap_or(&serde_json::Value::Null)
		.as_str()
		.unwrap_or_default();

	if ruma::identifiers_validation::server_name::validate(m_server).is_err() {
		debug_error!("response content missing or invalid");
		return WellKnown::Absent;
	}

	debug_info!("{dest:?} found at {m_server:?}");
	WellKnown::Delegated(m_server.into(), lifetime)
}

/// How long an answer may be kept by its cache headers.
///
/// `Cache-Control` goes before `Expires`, and an unreadable date is one already
/// past (RFC 9111 section 5.3). Without either it is about a day, spread so that
/// answers fetched together do not lapse together.
pub(super) fn lifetime(headers: &HeaderMap) -> Duration {
	let asked = |control: CacheControl| {
		if control.no_store() || control.no_cache() {
			Some(Duration::ZERO)
		} else {
			control.max_age()
		}
	};

	headers
		.typed_get()
		.and_then(asked)
		.or_else(|| until_expires(headers))
		.map(|asked| asked.clamp(MIN_LIFETIME, MAX_LIFETIME))
		.unwrap_or_else(|| secs(60 * 60 * 22..60 * 60 * 26))
}

fn until_expires(headers: &HeaderMap) -> Option<Duration> {
	let until =
		|expires: Expires| duration_since_epoch(SystemTime::from(expires)).saturating_sub(now());

	headers
		.typed_try_get()
		.map(|expires| expires.map(until))
		.unwrap_or(Some(Duration::ZERO))
}
