//! What a client is told when the policy server answers with an error.
//!
//! The answer goes out as it came, but where it would speak for this server or
//! leave a rate limit without a wait.

use std::time::Duration;

use http::StatusCode;
use ruma::api::error::{
	Error as RumaError, ErrorBody, ErrorKind, LimitExceededErrorData, RetryAfter,
	StandardErrorBody,
};
use tuwunel_core::Error;

/// Relays a policy server's rate limit that names no wait, with our own pause.
///
/// The errcode, message and status go out as [`relayed`] leaves them. The pause
/// goes into the body where the errcode has a field for it, and otherwise into
/// the `Retry-After` of an answer that is still a 429.
pub(super) fn relayed_limit(remote: RumaError, pause: Duration) -> Error {
	let RumaError { status_code, body } = relayable(remote);

	match body {
		| ErrorBody::Standard(StandardErrorBody {
			kind: ErrorKind::LimitExceeded(_),
			message,
		}) => {
			let retry_after = Some(RetryAfter::Delay(pause));
			let kind = ErrorKind::LimitExceeded(LimitExceededErrorData { retry_after });
			let body = StandardErrorBody::new(kind, message);

			Error::Ruma(RumaError::new(status_code, ErrorBody::Standard(body)))
		},
		| body if status_code == StatusCode::TOO_MANY_REQUESTS =>
			Error::Relayed(RumaError::new(status_code, body), pause),
		| body => Error::Ruma(RumaError::new(status_code, body)),
	}
}

/// Relays a policy server's error answer to the client.
///
/// The answer goes out verbatim, except where it would speak for the user's
/// own login or account: a 401 goes out as 403, and an errcode describing the
/// user's session, account or homeserver as 403 `M_FORBIDDEN`, keeping only
/// the policy server's message.
pub(super) fn relayed(remote: RumaError) -> Error { Error::Ruma(relayable(remote)) }

fn relayable(remote: RumaError) -> RumaError {
	let status = if remote.status_code == StatusCode::UNAUTHORIZED {
		StatusCode::FORBIDDEN
	} else {
		remote.status_code
	};

	match remote.body {
		| ErrorBody::Standard(StandardErrorBody { kind, message })
			if describes_client_session(&kind) =>
		{
			let body = StandardErrorBody::new(ErrorKind::forbidden(), message);

			RumaError::new(StatusCode::FORBIDDEN, ErrorBody::Standard(body))
		},
		| body => RumaError::new(status, body),
	}
}

/// Whether an errcode speaks of the user's own session, account or homeserver.
///
/// A third party cannot speak for any of them.
fn describes_client_session(kind: &ErrorKind) -> bool {
	matches!(
		kind,
		ErrorKind::UnknownToken(_)
			| ErrorKind::MissingToken
			| ErrorKind::UserDeactivated
			| ErrorKind::UserLocked
			| ErrorKind::UserSuspended
			| ErrorKind::ResourceLimitExceeded(_)
	) || kind.errcode().as_str().eq("M_CONSENT_NOT_GIVEN")
}
