use axum::Json;
use bytes::BytesMut;
use http::{HeaderName, HeaderValue, StatusCode, header::RETRY_AFTER};
use http_body_util::Full;
use ruma::{
	ServerName,
	api::{
		OutgoingResponseExt,
		client::uiaa::UiaaResponse,
		error::{Error as RumaError, ErrorBody, ErrorKind, StandardErrorBody},
	},
};

use super::Error;
use crate::{error, implement, utils::time::whole_seconds};

impl axum::response::IntoResponse for Error {
	fn into_response(self) -> axum::response::Response {
		let retry_after = self.retry_after_header();
		let response: UiaaResponse = self.into();
		let response = response
			.try_into_http_response::<BytesMut>()
			.inspect_err(|e| error!("error response error: {e}"))
			.map_or_else(
				|_| StatusCode::INTERNAL_SERVER_ERROR.into_response(),
				|r| {
					r.map(BytesMut::freeze)
						.map(Full::new)
						.into_response()
				},
			);

		// Ruma cuts off the fraction of a remote's wait, which would end it early.
		let retry_after =
			retry_after.filter(|_| response.status() == StatusCode::TOO_MANY_REQUESTS);

		(retry_after, response).into_response()
	}
}

impl From<Error> for UiaaResponse {
	#[inline]
	fn from(error: Error) -> Self {
		if let Error::Uiaa(uiaainfo) = error {
			return Self::AuthResponse(uiaainfo);
		}

		let status = match &error {
			| _ if withheld_origin(&error).is_some() => StatusCode::BAD_GATEWAY,

			// A remote's 401 reads to a client as its own session failing.
			| Error::Federation(..) if error.status_code() == StatusCode::UNAUTHORIZED =>
				StatusCode::BAD_REQUEST,

			// A remote's rate limit is on this server, so it gives the client no wait.
			| Error::Federation(..) | Error::Reqwest(..)
				if error.status_code() == StatusCode::TOO_MANY_REQUESTS =>
				StatusCode::BAD_GATEWAY,

			| _ => error.status_code(),
		};

		_ = status
			.is_server_error()
			.then(|| error!(?error, "request failed"));

		match error {
			| Error::HttpJson(_, Json(body)) =>
				Self::MatrixError(RumaError::new(status, ErrorBody::Json(body))),

			| error => matrix_response(status, error.client_body()),
		}
	}
}

impl Error {
	/// The standard error body a local client is answered with.
	///
	/// A remote's error of a kind we do not relay becomes an `M_UNKNOWN` body
	/// naming the remote. A body kept for a client to read later withholds the
	/// same detail the live response does. An `HttpJson` error is answered with
	/// its own JSON instead, which this standard form does not carry.
	#[must_use]
	pub fn client_body(&self) -> StandardErrorBody {
		withheld_origin(self)
			.map(|origin| format!("Request to {origin} failed."))
			.map(|message| StandardErrorBody::new(ErrorKind::Unknown, message))
			.unwrap_or_else(|| StandardErrorBody::new(self.kind(), self.sanitized_message()))
	}
}

/// The `Retry-After` header for an answer built by hand from this error.
///
/// Standard error responses already include it; a page or an OAuth answer must
/// attach it. An error that names no wait has none.
#[implement(Error)]
#[must_use]
pub fn retry_after_header(&self) -> Option<[(HeaderName, HeaderValue); 1]> {
	self.retry_after()
		.map(whole_seconds)
		.map(|wait| [(RETRY_AFTER, wait.as_secs().into())])
}

/// The remote whose error a local client is not shown, when this is one.
fn withheld_origin(error: &Error) -> Option<&ServerName> {
	match error {
		| Error::Federation(origin, remote) if !is_relayable(ruma_error_kind(remote)) =>
			Some(origin),
		| _ => None,
	}
}

/// Whether a remote server's error may be repeated to a local client.
///
/// A remote answers only for the resource it was asked about, so a kind
/// describing the caller's own session or this server's state is withheld: the
/// client has no way to tell the two apart and would act on it as ours.
fn is_relayable(kind: &ErrorKind) -> bool {
	use ErrorKind::*;

	matches!(
		kind,
		Forbidden
			| NotFound
			| UnsupportedRoomVersion
			| IncompatibleRoomVersion(..)
			| InviteBlocked
			| UnableToAuthorizeJoin
			| UnableToGrantJoin
	)
}

fn matrix_response(status: StatusCode, body: StandardErrorBody) -> UiaaResponse {
	UiaaResponse::MatrixError(RumaError::new(status, ErrorBody::Standard(body)))
}

pub(super) fn status_code(kind: &ErrorKind, hint: StatusCode) -> StatusCode {
	if hint == StatusCode::BAD_REQUEST {
		bad_request_code(kind)
	} else {
		hint
	}
}

pub(super) fn bad_request_code(kind: &ErrorKind) -> StatusCode {
	use ErrorKind::*;

	match kind {
		// 504
		| NotYetUploaded | ConnectionTimeout => StatusCode::GATEWAY_TIMEOUT,

		// 502
		| BadStatus(..) | ConnectionFailed | UnstableFedProxyConnectionFailed =>
			StatusCode::BAD_GATEWAY,

		// 429
		| LimitExceeded { .. } => StatusCode::TOO_MANY_REQUESTS,

		// 413
		| TooLarge => StatusCode::PAYLOAD_TOO_LARGE,

		// 409
		| CannotOverwriteMedia => StatusCode::CONFLICT,

		// 404
		| NotFound
		| NotImplemented
		| FeatureDisabled
		| Unrecognized
		| UnstableUnredactedContentDeleted => StatusCode::NOT_FOUND,

		// 403
		| BadState
		| GuestAccessForbidden
		| ThreepidAuthFailed
		| UserDeactivated
		| UserSuspended
		| ThreepidDenied
		| InviteBlocked
		| CannotLeaveServerNoticeRoom
		| WrongRoomKeysVersion { .. }
		| ResourceLimitExceeded { .. }
		| UnstableFedProxyDestinationDenied
		| UnstableFedProxyPathNotAllowed
		| Forbidden => StatusCode::FORBIDDEN,

		// 401
		| UnknownToken { .. } | MissingToken | Unauthorized | UserLocked =>
			StatusCode::UNAUTHORIZED,

		// 400
		| _ => StatusCode::BAD_REQUEST,
	}
}

pub(super) fn ruma_error_message(error: &RumaError) -> String {
	if let ErrorBody::Standard(StandardErrorBody { message, .. }) = &error.body {
		return message.clone();
	}

	format!("{error}")
}

pub(super) fn ruma_error_kind(e: &RumaError) -> &ErrorKind {
	e.error_kind().unwrap_or(&ErrorKind::Unknown)
}

pub(super) fn io_error_code(kind: std::io::ErrorKind) -> StatusCode {
	use std::io::ErrorKind;

	match kind {
		| ErrorKind::InvalidInput => StatusCode::BAD_REQUEST,
		| ErrorKind::PermissionDenied => StatusCode::FORBIDDEN,
		| ErrorKind::NotFound => StatusCode::NOT_FOUND,
		| ErrorKind::TimedOut => StatusCode::GATEWAY_TIMEOUT,
		| ErrorKind::FileTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
		| ErrorKind::StorageFull => StatusCode::INSUFFICIENT_STORAGE,
		| ErrorKind::Interrupted => StatusCode::SERVICE_UNAVAILABLE,
		| _ => StatusCode::INTERNAL_SERVER_ERROR,
	}
}
