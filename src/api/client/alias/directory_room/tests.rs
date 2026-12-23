use std::io::ErrorKind::Interrupted;

use ruma::{
	api::error::{ErrorBody, ErrorKind, StandardErrorBody},
	owned_server_name,
};
use tuwunel_core::{Error, err, http::StatusCode};

use super::unresolved;

#[test]
fn an_unreachable_server_is_reported() {
	let error = unresolved(err!(Request(ConnectionFailed("Failed to fetch alias."))));

	assert!(matches!(error, Error::Request(ErrorKind::ConnectionFailed, ..)), "{error:?}");
	assert_eq!(error.status_code(), StatusCode::BAD_GATEWAY, "{error:?}");
}

/// Every other failure reads as an unknown alias.
///
/// The remote's answer carries the errcode of an unreachable server, which must
/// not pass for our own verdict.
#[test]
fn other_failures_read_as_an_unknown_alias() {
	let body = StandardErrorBody::new(ErrorKind::ConnectionFailed, "Not ours.".to_owned());
	let answered = ErrorBody::Standard(body).into_error(StatusCode::BAD_GATEWAY);
	let failures = [
		err!(Request(Forbidden("Federation is disabled."))),
		Error::Io(Interrupted.into()),
		Error::Federation(owned_server_name!("remote.example"), answered),
	];

	for failure in failures {
		let error = unresolved(failure);

		assert!(matches!(error, Error::Request(ErrorKind::NotFound, ..)), "{error:?}");
		assert_eq!(error.status_code(), StatusCode::NOT_FOUND, "{error:?}");
	}
}
