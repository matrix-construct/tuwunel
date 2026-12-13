//! Tests the Web Push send against a TLS push service.
//!
//! One boot runs every case in turn against one push service, each case
//! taking the requests it caused.

use std::{
	io::ErrorKind as IoErrorKind,
	net::TcpListener,
	time::{Duration, UNIX_EPOCH},
};

use axum::http::{
	HeaderMap, HeaderName, HeaderValue, Method, StatusCode,
	header::{AUTHORIZATION, CONTENT_ENCODING, CONTENT_TYPE, LOCATION, RETRY_AFTER},
};
use tuwunel_core::{
	Error, Result, err,
	ruma::api::error::{ErrorKind, RetryAfter},
	utils::{future::within, time::now},
};
use tuwunel_service::{Services, pusher::Answer};

use super::{fixture::boot, push_service::PushService};

const ENDPOINT: &str = "/push/v2/abc?up=1";

/// The deadline every send is given.
///
/// Every case answers at once, so none comes near it.
const DEADLINE: Duration = Duration::from_secs(10);

/// A refusal before connecting must arrive within this time.
///
/// A refusal opens no connection, so a second is ample; a send to the denied
/// address that did connect would wait out the connect timeout instead.
const PROMPT: Duration = Duration::from_secs(1);

/// The send posts the caller's bytes and headers to the endpoint as stored
/// and hands back the push service's answer, whatever its status.
///
/// It follows no redirect, refuses plain HTTP and a denied address before
/// connecting, and reads `Retry-After` in both of its forms.
pub(super) fn transport() -> Result {
	let options = [
		"logging.enable=false",
		"network.http.allow_invalid_tls_certificates=true",
		r#"network.http.ip_range_denylist=["10.0.0.0/8"]"#,
	];

	boot("webpush-transport", options, exercise)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, _: &str) -> Result {
	let mut push = PushService::start(services).await?;

	delivers_bytes_and_headers_verbatim(services, &mut push).await?;
	passes_retry_after_seconds(services, &mut push).await?;
	passes_retry_after_http_date(services, &mut push).await?;
	does_not_follow_redirects(services, &mut push).await?;
	refuses_a_denied_ip_literal_before_connecting(services, &mut push).await?;
	refuses_an_unparsable_endpoint(services).await?;
	refuses_plain_http(services).await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn delivers_bytes_and_headers_verbatim(
	services: &Services,
	push: &mut PushService,
) -> Result {
	let headers: HeaderMap = [
		(HeaderName::from_static("ttl"), HeaderValue::from_static("60")),
		(HeaderName::from_static("urgency"), HeaderValue::from_static("high")),
		(CONTENT_ENCODING, HeaderValue::from_static("aes128gcm")),
		(CONTENT_TYPE, HeaderValue::from_static("application/octet-stream")),
		(AUTHORIZATION, HeaderValue::from_static("vapid t=token, k=key")),
	]
	.into_iter()
	.collect();

	let body: Vec<u8> = (0..64).collect();
	let answer = services
		.pusher
		.send_webpush(&push.url(ENDPOINT), headers.clone(), body.clone(), DEADLINE)
		.await?;

	assert_eq!(answer.status, StatusCode::CREATED);
	assert_eq!(answer.retry_after, None);

	let request = push.next().await?;

	assert_eq!(request.method, Method::POST);
	assert_eq!(request.target(), ENDPOINT);
	assert_eq!(request.body, body);

	for (name, value) in &headers {
		assert_eq!(request.headers.get(name), Some(value), "header {name}");
	}

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn passes_retry_after_seconds(services: &Services, push: &mut PushService) -> Result {
	push.reply(StatusCode::TOO_MANY_REQUESTS, [(RETRY_AFTER, HeaderValue::from_static("120"))]);

	let answer = send(services, push).await?;

	assert_eq!(answer.status, StatusCode::TOO_MANY_REQUESTS);
	assert_eq!(answer.retry_after, Some(Duration::from_secs(120)));

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn passes_retry_after_http_date(services: &Services, push: &mut PushService) -> Result {
	let hour = Duration::from_secs(3600);
	let date = UNIX_EPOCH
		.checked_add(now().saturating_add(hour))
		.map(RetryAfter::DateTime)
		.expect("an hour from now is a time");

	let date = HeaderValue::try_from(&date).expect("the date is a header value");

	push.reply(StatusCode::SERVICE_UNAVAILABLE, [(RETRY_AFTER, date)]);

	let answer = send(services, push).await?;
	let wait = answer
		.retry_after
		.expect("an HTTP-date Retry-After is passed on");

	let window = hour.saturating_sub(Duration::from_secs(10))..=hour;

	assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
	assert!(window.contains(&wait), "waits {wait:?}");

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn does_not_follow_redirects(services: &Services, push: &mut PushService) -> Result {
	let elsewhere = HeaderValue::try_from(push.url("/elsewhere"))?;

	push.reply(StatusCode::TEMPORARY_REDIRECT, [(LOCATION, elsewhere)]);

	let answer = send(services, push).await?;

	assert_eq!(answer.status, StatusCode::TEMPORARY_REDIRECT);
	assert!(push.none_yet(), "the redirect was followed");

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn refuses_a_denied_ip_literal_before_connecting(
	services: &Services,
	push: &mut PushService,
) -> Result {
	let error = refusal(services, "https://10.0.0.1/push").await?;

	assert!(matches!(error.kind(), ErrorKind::Forbidden), "unexpected error: {error}");
	assert!(push.none_yet());

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn refuses_an_unparsable_endpoint(services: &Services) -> Result {
	let error = refusal(services, "not a url").await?;

	assert!(matches!(error.kind(), ErrorKind::InvalidParam), "unexpected error: {error}");

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn refuses_plain_http(services: &Services) -> Result {
	let listener = TcpListener::bind(("127.0.0.1", 0))?;
	let url = format!("http://{}/push/token?up=1", listener.local_addr()?);

	listener.set_nonblocking(true)?;

	let error = refusal(services, &url).await?;

	assert!(!error.to_string().contains("token"), "the error names the endpoint: {error}");

	let accepted = listener.accept().map_err(|e| e.kind());

	assert_eq!(accepted.err(), Some(IoErrorKind::WouldBlock), "plain HTTP connected");

	Ok(())
}

/// Sends an empty message to the endpoint and takes the request it made.
///
/// Taking it leaves the record empty, so each later case sees only the
/// requests it caused.
#[tracing::instrument(level = "debug", skip_all)]
async fn send(services: &Services, push: &mut PushService) -> Result<Answer> {
	let answer = services
		.pusher
		.send_webpush(&push.url(ENDPOINT), HeaderMap::new(), Vec::new(), DEADLINE)
		.await?;

	assert_eq!(push.next().await?.target(), ENDPOINT);

	Ok(answer)
}

/// Sends an empty message to a URL the send must refuse, and returns the error.
///
/// A refusal comes before any connection, so it must arrive within [`PROMPT`];
/// a send that waits on a connect fails the test instead of hanging it.
#[tracing::instrument(level = "debug", skip_all)]
async fn refusal(services: &Services, url: &str) -> Result<Error> {
	let send = services
		.pusher
		.send_webpush(url, HeaderMap::new(), Vec::new(), DEADLINE);

	within(PROMPT, send, "the refusal waited on a connect")
		.await?
		.err()
		.ok_or_else(|| err!("the send to {url} was not refused"))
}
