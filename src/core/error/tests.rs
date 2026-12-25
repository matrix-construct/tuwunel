use std::{
	borrow::Cow,
	fmt::Error as FmtError,
	io::Error as IoError,
	sync::{Arc, Mutex},
	time::{Duration, SystemTime},
};

use axum::{Json, response::IntoResponse};
use http::{Response as HttpResponse, StatusCode, header::RETRY_AFTER};
use reqwest::Response as ReqwestResponse;
use ruma::{
	OwnedServerName, RoomVersionId,
	api::{
		client::uiaa::UiaaResponse,
		error::{
			Error as RumaError, ErrorBody, ErrorKind, IncompatibleRoomVersionErrorData,
			LimitExceededErrorData, RetryAfter, StandardErrorBody, UnknownTokenErrorData,
			UserLimitExceededErrorData,
		},
	},
};
use serde_json::json;
use tracing::{Level, subscriber::set_default};
use tracing_subscriber::{layer::SubscriberExt, registry};

use super::{Error, error_chain, response::ruma_error_kind};
use crate::log::capture::{Capture, Data, Layer, State, Value};

type Logged = Arc<Mutex<Vec<Value>>>;

const REMOTE_MESSAGE: &str = "your session was revoked";

#[test]
fn database_details_are_withheld() {
	let message = message_of(Error::Database("room state key leaked".into()));

	assert_eq!(message, "Database error occurred.");
}

#[test]
fn io_details_are_withheld() {
	let message = message_of(Error::Io(IoError::other("storage path leaked")));

	assert_eq!(message, "I/O error occurred.");
}

#[test]
fn a_remote_unknown_token_is_withheld() {
	let (status, kind) = client_response(remote(unknown_token(), StatusCode::UNAUTHORIZED));

	assert_eq!(status, StatusCode::BAD_GATEWAY, "the remote status is dropped");
	assert_eq!(kind, ErrorKind::Unknown, "the remote errcode is dropped");
}

#[test]
fn our_own_unknown_token_still_reaches_the_client() {
	let ours = [
		Error::unknown_token(false, "Unknown access token."),
		Error::Request(unknown_token(), Cow::Borrowed(""), StatusCode::UNAUTHORIZED),
	];

	for error in ours {
		let (status, kind) = client_response(error);

		assert_eq!(status, StatusCode::UNAUTHORIZED, "our own token errors are unaffected");
		assert_eq!(kind, unknown_token());
	}
}

#[test]
fn a_locked_account_error_carries_a_401() {
	let ours = [
		Error::BadRequest(ErrorKind::UserLocked, "This account has been locked."),
		Error::Request(ErrorKind::UserLocked, Cow::Borrowed(""), StatusCode::BAD_REQUEST),
	];

	for error in ours {
		let (status, kind) = client_response(error);

		assert_eq!(status, StatusCode::UNAUTHORIZED, "MSC3939 requires 401 for a locked account");
		assert_eq!(kind, ErrorKind::UserLocked);
	}
}

#[test]
fn a_suspended_account_error_carries_a_403() {
	let ours = [
		Error::BadRequest(ErrorKind::UserSuspended, "This account has been suspended."),
		Error::Request(ErrorKind::UserSuspended, Cow::Borrowed(""), StatusCode::BAD_REQUEST),
	];

	for error in ours {
		let (status, kind) = client_response(error);

		assert_eq!(status, StatusCode::FORBIDDEN, "suspended accounts require 403");
		assert_eq!(kind, ErrorKind::UserSuspended);
	}
}

#[test]
fn a_denied_destination_is_forbidden() {
	let (status, kind) = client_response(Error::DeniedDestination("10.0.0.1 is denied".into()));

	assert_eq!(status, StatusCode::FORBIDDEN, "the configuration refused the destination");
	assert_eq!(kind, ErrorKind::Forbidden);
}

#[test]
fn a_remote_uri_bearing_error_is_withheld() {
	let user_limit = ErrorKind::UserLimitExceeded(UserLimitExceededErrorData {
		info_uri: "https://remote.example/pay".to_owned(),
		can_upgrade: false,
	});

	let (_, kind) = client_response(remote(user_limit, StatusCode::FORBIDDEN));

	assert_eq!(kind, ErrorKind::Unknown, "a remote-chosen uri does not reach the client");
}

#[test]
fn a_remote_room_error_is_relayed() {
	for (remote_kind, remote_status) in [
		(ErrorKind::Forbidden, StatusCode::FORBIDDEN),
		(ErrorKind::NotFound, StatusCode::NOT_FOUND),
		(ErrorKind::UnsupportedRoomVersion, StatusCode::BAD_REQUEST),
		(
			ErrorKind::IncompatibleRoomVersion(IncompatibleRoomVersionErrorData::new(
				RoomVersionId::V11,
			)),
			StatusCode::BAD_REQUEST,
		),
		(ErrorKind::InviteBlocked, StatusCode::FORBIDDEN),
		(ErrorKind::UnableToAuthorizeJoin, StatusCode::BAD_REQUEST),
		(ErrorKind::UnableToGrantJoin, StatusCode::BAD_REQUEST),
	] {
		let (status, kind) = client_response(remote(remote_kind.clone(), remote_status));

		assert_eq!(status, remote_status, "the room's own failure keeps its status");
		assert_eq!(kind, remote_kind, "the room's own failure keeps its errcode");
	}
}

#[test]
fn a_withheld_error_does_not_quote_the_remote() {
	let message = message_of(remote(unknown_token(), StatusCode::UNAUTHORIZED));

	assert!(!message.contains(REMOTE_MESSAGE), "the remote's own text is not repeated");
	assert!(message.contains("remote.example"), "the origin is still named");
}

#[test]
fn a_withheld_error_is_logged() {
	let error = remote(unknown_token(), StatusCode::UNAUTHORIZED);
	let ((status, kind), logged) = errors_logged_by(|| client_response(error));

	assert_eq!(status, StatusCode::BAD_GATEWAY, "the client is still answered 502");
	assert_eq!(kind, ErrorKind::Unknown, "the client still reads no remote errcode");

	let quotes_the_remote = |(name, text): &Value| {
		*name == "error" && text.contains(REMOTE_MESSAGE) && text.contains("remote.example")
	};

	assert!(
		logged.iter().any(quotes_the_remote),
		"the remote's answer is logged: {logged:?}"
	);
}

/// Runs `f` and returns its output with the fields of every ERROR event it
/// emitted.
///
/// The capture's subscriber is the calling thread's default only while `f`
/// runs, so an event logged on another thread is not seen.
fn errors_logged_by<T>(f: impl FnOnce() -> T) -> (T, Vec<Value>) {
	let state = Arc::new(State::new());
	let logged: Logged = Arc::default();
	let sink = logged.clone();
	let is_error = |data: Data<'_>| data.level() == Level::ERROR;
	let capture = Capture::new(&state, Some(is_error), move |data: Data<'_>| {
		sink.lock()
			.expect("locked")
			.extend_from_slice(data.values);
	});

	let output = {
		let _capture = capture.start();
		let _subscriber = set_default(registry().with(Layer::new(&state)));

		f()
	};

	let logged = logged.lock().expect("locked").clone();

	(output, logged)
}

#[test]
fn a_relayed_error_never_keeps_a_401() {
	let (status, kind) = client_response(remote(ErrorKind::Forbidden, StatusCode::UNAUTHORIZED));

	assert_eq!(status, StatusCode::BAD_REQUEST, "a remote cannot answer 401 through us");
	assert_eq!(kind, ErrorKind::Forbidden, "its errcode is still relayed");
}

#[test]
fn a_relayed_error_attributes_the_remote() {
	let message = message_of(remote(ErrorKind::Forbidden, StatusCode::FORBIDDEN));

	assert!(
		message.contains("remote.example"),
		"a relayed message carries the remote's own text, so it must name whose it is"
	);
}

#[test]
fn a_json_error_reaches_the_client_as_written() {
	let body = json!({
		"errcode": "UK.TIMEDOUT.MSC4406.SENDER_IGNORED",
		"error": "You have ignored the user that sent this event",
		"sender": "@ignored:example.com",
	});

	let error = matrix_error(Error::HttpJson(StatusCode::NOT_FOUND, Json(body.clone())));

	assert_eq!(error.status_code, StatusCode::NOT_FOUND, "the caller's status is kept");

	let ErrorBody::Json(sent) = error.body else {
		panic!("the response carries the caller's JSON body")
	};

	assert_eq!(sent, body, "the body is sent unchanged");
}

#[test]
fn a_single_error_chain_has_no_separator() {
	assert_eq!(
		error_chain(&FmtError),
		FmtError.to_string(),
		"a lone error is its own display text"
	);
}

#[test]
fn an_error_chain_separates_its_source() {
	let source = IoError::other(FmtError);
	let error = Error::Io(source);

	assert_eq!(
		error_chain(&error),
		format!("{error}; caused by: {FmtError}"),
		"a source is appended behind the separator"
	);
}

/// A rate limit's `Retry-After` reads as the wait from now, ours or a remote's.
///
/// Any other error, or a limit naming no wait, has none.
#[test]
fn retry_hold_from_error() {
	let hour = Duration::from_hours(1);
	let limited = |retry_after| ErrorKind::LimitExceeded(LimitExceededErrorData { retry_after });
	let ours = |retry_after| {
		let kind = limited(retry_after);

		Error::Request(kind, Cow::Borrowed(""), StatusCode::TOO_MANY_REQUESTS)
	};

	let delayed = ours(Some(RetryAfter::Delay(hour))).retry_after();
	let dated = ours(Some(RetryAfter::DateTime(SystemTime::now() + hour))).retry_after();
	let past = ours(Some(RetryAfter::DateTime(SystemTime::UNIX_EPOCH))).retry_after();
	let remote = remote(limited(Some(RetryAfter::Delay(hour))), StatusCode::TOO_MANY_REQUESTS);

	assert_eq!(delayed, Some(hour));
	assert!(dated.is_some_and(|wait| wait <= hour && wait > hour / 2), "{dated:?}");
	assert_eq!(past, Some(Duration::ZERO));
	assert_eq!(remote.retry_after(), Some(hour));
	assert_eq!(ours(None).retry_after(), None);
	assert_eq!(Error::BadRequest(ErrorKind::forbidden(), "no").retry_after(), None);
	assert_eq!(Error::Io(IoError::other("busy")).retry_after(), None);
}

/// The rate-limit constructor answers 429 `M_LIMIT_EXCEEDED`.
///
/// It carries its wait as a `Retry-After` delay in whole seconds, rounded up,
/// which `retry_after` reads back. A zero delay stays zero.
#[test]
fn limit_exceeded_carries_its_wait() {
	let error = Error::limit_exceeded(Duration::from_millis(2_400), "slow down");
	let retry_after = error.retry_after();
	let wait = Duration::from_secs(3);
	let expected = LimitExceededErrorData {
		retry_after: Some(RetryAfter::Delay(wait)),
	};

	assert_eq!(retry_after, Some(wait));
	assert_eq!(
		client_response(error),
		(StatusCode::TOO_MANY_REQUESTS, ErrorKind::LimitExceeded(expected))
	);

	let unheld = Error::limit_exceeded(Duration::ZERO, "slow down");

	assert_eq!(unheld.retry_after(), Some(Duration::ZERO));
}

/// An answer built by hand carries the header the error itself would send.
///
/// An error without a wait adds no header.
#[test]
fn a_page_names_the_wait_of_its_error() {
	let limited = || Error::limit_exceeded(Duration::from_millis(2_400), "slow down");
	let page = (limited().retry_after_header(), "page").into_response();
	let own = limited().into_response();
	let unlimited = Error::BadRequest(ErrorKind::forbidden(), "no");

	let delay = &page.headers()[RETRY_AFTER];

	assert_eq!(delay, "3");
	assert_eq!(delay, own.headers()[RETRY_AFTER]);
	assert!(unlimited.retry_after_header().is_none());
}

/// A remote's wait goes out in whole seconds, never sooner than it asked.
///
/// The body keeps the remote's own figure. An errcode without a field for a wait
/// goes out unchanged beside the header, and a remote's limit withheld from the
/// client names no wait at all.
#[test]
fn a_remote_wait_is_rounded_up_in_the_header() {
	let retry_after = Some(RetryAfter::Delay(Duration::from_millis(500)));
	let limited = || ErrorKind::LimitExceeded(LimitExceededErrorData { retry_after });
	let body = ErrorBody::Standard(StandardErrorBody::new(limited(), "Slow down".into()));
	let relayed = || Error::Ruma(RumaError::new(StatusCode::TOO_MANY_REQUESTS, body.clone()));
	let withheld = remote(limited(), StatusCode::TOO_MANY_REQUESTS).into_response();
	let busy = ErrorBody::Standard(StandardErrorBody::new(ErrorKind::Unknown, "Busy".into()));
	let busy = RumaError::new(StatusCode::TOO_MANY_REQUESTS, busy);
	let paused = || Error::Relayed(busy.clone(), Duration::from_secs(15));

	assert_eq!(relayed().into_response().headers()[RETRY_AFTER], "1");
	assert_eq!(client_response(relayed()).1, limited());
	assert_eq!(paused().into_response().headers()[RETRY_AFTER], "15");
	assert_eq!(client_response(paused()), (StatusCode::TOO_MANY_REQUESTS, ErrorKind::Unknown));
	assert_eq!(withheld.status(), StatusCode::BAD_GATEWAY);
	assert!(!withheld.headers().contains_key(RETRY_AFTER));
}

/// A remote's rate limit is on this server, not on the client.
///
/// The 429 of an identity provider, or of a homeserver whose error is relayed,
/// goes out as a bad gateway; other statuses are unchanged.
#[test]
fn a_remote_rate_limit_is_a_bad_gateway() {
	let answered = |status| {
		let answer = HttpResponse::builder()
			.status(status)
			.body(String::new())
			.expect("a status alone makes a response");

		let refusal = ReqwestResponse::from(answer)
			.error_for_status()
			.expect_err("an error status");

		client_response(refusal.into()).0
	};

	assert_eq!(answered(StatusCode::TOO_MANY_REQUESTS), StatusCode::BAD_GATEWAY);
	assert_eq!(answered(StatusCode::NOT_FOUND), StatusCode::NOT_FOUND);

	let relayed = remote(ErrorKind::forbidden(), StatusCode::TOO_MANY_REQUESTS);

	assert_eq!(client_response(relayed), (StatusCode::BAD_GATEWAY, ErrorKind::forbidden()));
}

fn unknown_token() -> ErrorKind {
	ErrorKind::UnknownToken(UnknownTokenErrorData { soft_logout: false })
}

fn remote(kind: ErrorKind, status: StatusCode) -> Error {
	let origin = OwnedServerName::try_from("remote.example").expect("the server name parses");
	let body =
		ErrorBody::Standard(StandardErrorBody { kind, message: REMOTE_MESSAGE.to_owned() });

	Error::Federation(origin, body.into_error(status))
}

fn client_response(error: Error) -> (StatusCode, ErrorKind) {
	let error = matrix_error(error);
	let kind = ruma_error_kind(&error).clone();

	(error.status_code, kind)
}

fn message_of(error: Error) -> String {
	let ErrorBody::Standard(StandardErrorBody { message, .. }) = matrix_error(error).body else {
		panic!("the response carries a standard body")
	};

	message
}

fn matrix_error(error: Error) -> RumaError {
	let UiaaResponse::MatrixError(error) = UiaaResponse::from(error) else {
		panic!("a non-uiaa error becomes a matrix error")
	};

	error
}
