use bytes::BytesMut;
use ruma::api::{
	OutgoingRequestExt,
	appservice::{Registration, ping::send_ping},
	error::{BadStatusErrorData, ErrorKind},
};
use tuwunel_core::{
	Error, Result, err, http::StatusCode, implement, utils::string_from_bytes, warn,
};

use super::request::with_access_token;
use crate::client::read_response_capped;

/// Pings an appservice per MSC2659, surfacing the spec's failure error codes.
///
/// Returns `Ok(())` without pinging when the registration has no URL set.
#[implement(super::Service)]
pub async fn ping(
	&self,
	registration: Registration,
	request: send_ping::v1::Request,
) -> Result<()> {
	let Some(dest) = registration.url else {
		return Ok(());
	};

	if dest == *"null" || dest.is_empty() {
		return Ok(());
	}

	let (base, client) = self.transport(&dest)?;
	let hs_token = registration.hs_token.as_str();
	let http_request = request
		.try_into_http_request::<BytesMut>(base, hs_token, ())
		.map_err(|e| {
			err!(Request(ConnectionFailed(warn!(
				appservice = %registration.id,
				%dest,
				?e,
				"Cannot build a request to appservice"
			))))
		})?
		.map(BytesMut::freeze);

	let reqwest_request = with_access_token(http_request, hs_token)?;

	let response = client
		.execute(reqwest_request)
		.await
		.map_err(|e| {
			// The URL carries the hs_token in its access_token query.
			let e = e.without_url();

			if e.is_timeout() {
				err!(Request(ConnectionTimeout(warn!(
					appservice = %registration.id,
					%dest,
					?e,
					"Connection to appservice timed out"
				))))
			} else {
				err!(Request(ConnectionFailed(warn!(
					appservice = %registration.id,
					%dest,
					?e,
					"Could not send request to appservice"
				))))
			}
		})?;

	let status = response.status();
	if status.is_success() {
		return Ok(());
	}

	let limit = self
		.services
		.config
		.network
		.http
		.max_response_size;

	let body = read_response_capped(response, limit)
		.await
		.ok()
		.and_then(|body| string_from_bytes(&body).ok());

	warn!(
		appservice = %registration.id,
		%status,
		%dest,
		"Appservice returned unsuccessful HTTP response to ping"
	);

	Err(Error::Request(
		ErrorKind::BadStatus(BadStatusErrorData { status: Some(status), body }),
		format!("Appservice returned status {status}").into(),
		StatusCode::BAD_REQUEST,
	))
}
