use std::str;

use axum::{
	Error as AxumError, RequestExt, RequestPartsExt,
	body::{Body, to_bytes},
	extract::Path,
};
use axum_extra::extract::cookie::CookieJar;
use bytes::Bytes;
use http::request::Parts;
use http_body_util::LengthLimitError;
use serde::Deserialize;
use tower_http::timeout::TimeoutError;
use tuwunel_core::{
	Error, Result, err, error::is_caused_by, smallstr::SmallString, smallvec::SmallVec,
};
use tuwunel_service::Services;

#[derive(Debug, Deserialize)]
pub(super) struct QueryParams {
	pub(super) user_id: Option<UserId>,

	pub(super) device_id: Option<DeviceId>,

	#[serde(rename = "org.matrix.msc3202.device_id")]
	pub(super) msc3202_device_id: Option<DeviceId>,
}

impl QueryParams {
	pub(super) fn device_id(&self) -> Option<&str> {
		self.device_id
			.as_deref()
			.or(self.msc3202_device_id.as_deref())
	}
}

pub(super) type UserId = SmallString<[u8; 48]>;
pub(super) type DeviceId = SmallString<[u8; 24]>;

#[derive(Debug)]
pub(super) struct Request {
	pub(super) cookie: CookieJar,
	pub(super) path: Path<PathParams>,
	pub(super) query: QueryParams,
	pub(super) body: Bytes,
	pub(super) parts: Parts,
}

pub(super) type PathParams = SmallVec<[PathParam; 8]>;
pub(super) type PathParam = SmallString<[u8; 32]>;

#[tracing::instrument(
	name = "parse",
	level = "trace",
	skip_all,
	err(level = "debug")
)]
pub(super) async fn from(services: &Services, request: http::Request<Body>) -> Result<Request> {
	let limited = request.with_limited_body();
	let (mut parts, body) = limited.into_parts();
	let path: Path<PathParams> = parts.extract().await?;

	from_parts(services, parts, body, path).await
}

/// Builds a request from its parts and the path parameters its route matched.
///
/// A request no route matched passes no parameters.
pub(super) async fn from_parts(
	services: &Services,
	parts: Parts,
	body: Body,
	path: Path<PathParams>,
) -> Result<Request> {
	let cookie = CookieJar::from_headers(&parts.headers);

	let query = parts.uri.query().unwrap_or_default();
	let query = serde_html_form::from_str(query)
		.map_err(|e| err!(Request(InvalidParam("Failed to read query parameters: {e}"))))?;

	let body = read_body(services, body).await?;

	Ok(Request { cookie, path, query, body, parts })
}

/// Reads a request body up to the configured request size.
///
/// See [`read_body_limited`] for how read errors are classified.
#[tracing::instrument(level = "trace", skip_all, err(level = "debug"))]
pub async fn read_body(services: &Services, body: Body) -> Result<Bytes> {
	read_body_limited(body, services.server.config.http.max_request_size).await
}

/// Reads a request body up to `limit` bytes.
///
/// A longer body is refused as too large, one that stops arriving for
/// `http.receive_timeout` as timed out, and any other failure as a bad request.
/// Some clients take "too large" as final and never send the body again.
#[tracing::instrument(level = "trace", skip_all, err(level = "debug"))]
pub async fn read_body_limited(body: Body, limit: usize) -> Result<Bytes> {
	to_bytes(body, limit).await.map_err(unreadable)
}

fn unreadable(e: AxumError) -> Error {
	match e {
		| e if is_caused_by::<LengthLimitError>(&e) =>
			err!(Request(TooLarge("Request body too large: {e}"))),
		| e if is_caused_by::<TimeoutError>(&e) =>
			err!(RequestStatus(GATEWAY_TIMEOUT, Unknown("The request body stopped arriving."))),
		| e => err!(Request(Unknown("The request body could not be read: {e}"))),
	}
}
