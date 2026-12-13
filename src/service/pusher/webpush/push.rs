use std::time::Duration;

use futures::TryFutureExt;
use http::{
	HeaderMap, HeaderName, HeaderValue, StatusCode,
	header::{AUTHORIZATION, CONTENT_ENCODING, CONTENT_TYPE},
};
use ruma::api::client::push::WebPushPusherData;
use tuwunel_core::{Result, implement, utils::webpush::Subscription};
use url::Url;

use super::{super::Service, Answer};

const TTL: HeaderName = HeaderName::from_static("ttl"); // RFC 8030 §5.2

const URGENCY: HeaderName = HeaderName::from_static("urgency"); // RFC 8030 §5.3

/// One Web Push message, before it is sealed for its subscription.
///
/// The body is sealed afresh for each send; `ttl` and `urgent` become the
/// `TTL` and `Urgency` headers, and `deadline` bounds the whole exchange.
pub(in super::super) struct Message<'a> {
	/// The plaintext the client's push handler receives.
	pub(in super::super) body: &'a [u8],

	/// How long the push service may hold the message for an offline device.
	pub(in super::super) ttl: Duration,

	/// Whether the push service may wake the device for it.
	pub(in super::super) urgent: bool,

	/// How long the send may take, the answer's body included.
	pub(in super::super) deadline: Duration,
}

/// What a push service's answer means for the subscription it went to.
///
/// A registration fails on `Gone` alone; every other verdict leaves the pusher
/// awaiting activation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in super::super) enum Verdict {
	/// Accepted for delivery: any 2xx.
	Delivered,

	/// The subscription expired, was revoked, or is bound to another VAPID
	/// key: 404, 410 or 403.
	Gone,

	/// The push service asked the sender to slow down: 429, with the
	/// `Retry-After` delay when it sent one.
	Throttled(Option<Duration>),

	/// The message itself was refused, and would be again: 400, 401 or 413.
	Refused,

	/// Anything else, which a later attempt may get past, with its status.
	Failed(StatusCode),
}

/// Seals a message for a Web Push pusher and posts it to the push service.
///
/// The request carries the server's VAPID token for the push service's origin,
/// and the push service's status comes back as a [`Verdict`].
///
/// # Errors
///
/// The pushkey and secret do not form a subscription, the message does not
/// fit, Web Push is off, or the send fails before the push service answers.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub(in super::super) async fn push(
	&self,
	pushkey: &str,
	binding: &WebPushPusherData,
	message: Message<'_>,
) -> Result<Verdict> {
	let body = Subscription::parse(pushkey, &binding.auth)?.encrypt(message.body)?;
	let endpoint = Url::parse(&binding.url)?;
	let authorization = self.vapid_authorization(&endpoint).await?;
	let urgency = if message.urgent { "high" } else { "normal" };
	let headers: HeaderMap = [
		(CONTENT_ENCODING, HeaderValue::from_static("aes128gcm")),
		(CONTENT_TYPE, HeaderValue::from_static("application/octet-stream")),
		(TTL, HeaderValue::from(message.ttl.as_secs())),
		(URGENCY, HeaderValue::from_static(urgency)),
		(AUTHORIZATION, authorization),
	]
	.into_iter()
	.collect();

	self.send_webpush(endpoint.as_str(), headers, body, message.deadline)
		.map_ok(Verdict::from)
		.await
}

impl From<Answer> for Verdict {
	fn from(Answer { status, retry_after }: Answer) -> Self {
		match status {
			| _ if status.is_success() => Self::Delivered,
			| StatusCode::NOT_FOUND | StatusCode::GONE | StatusCode::FORBIDDEN => Self::Gone,
			| StatusCode::TOO_MANY_REQUESTS => Self::Throttled(retry_after),
			| StatusCode::BAD_REQUEST
			| StatusCode::UNAUTHORIZED
			| StatusCode::PAYLOAD_TOO_LARGE => Self::Refused,
			| _ => Self::Failed(status),
		}
	}
}
