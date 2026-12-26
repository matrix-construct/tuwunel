use std::{fmt::Debug, mem};

use bytes::{Bytes, BytesMut};
use reqwest::Request;
use ruma::api::{
	IncomingResponseExt, OutgoingRequest, OutgoingRequestExt, appservice::Registration,
	auth_scheme::AuthScheme, path_builder::PathBuilder,
};
use tuwunel_core::{
	Err, Result, debug_error, err, implement, trace, utils::string_from_bytes, warn,
};

use super::destination;
use crate::client::read_response_capped;

/// Sends a request to an appservice
///
/// Only returns Ok(None) if there is no url specified in the appservice
/// registration file
#[implement(super::Service)]
pub async fn send_request<T>(
	&self,
	registration: Registration,
	request: T,
) -> Result<Option<T::IncomingResponse>>
where
	T: OutgoingRequest + Debug + Send,
	for<'a> T::Authentication: AuthScheme<Input<'a> = &'a str>,
	for<'a> T::PathBuilder: PathBuilder<Input<'a> = ()>,
{
	let Some(dest) = destination(&registration) else {
		return Ok(None);
	};

	trace!("Appservice URL \"{dest}\", Appservice ID: {}", registration.id);

	let (base, client) = self.transport(dest)?;
	let hs_token = registration.hs_token.as_str();
	let http_request = request
		.try_into_http_request::<BytesMut>(base, hs_token, ())
		.map_err(|e| {
			err!(BadServerResponse(warn!(
				appservice = %registration.id,
				%dest,
				?e,
				"Cannot build a request to appservice"
			)))
		})?
		.map(BytesMut::freeze);

	let reqwest_request = with_access_token(http_request, hs_token)?;

	let mut response = client
		.execute(reqwest_request)
		.await
		.map_err(|e| {
			// The URL carries the hs_token in its access_token query.
			let e = e.without_url();

			warn!(
				"Could not send request to appservice \"{}\" at {dest}: {e:?}",
				registration.id
			);
			e
		})?;

	// reqwest::Response -> http::Response conversion
	let status = response.status();
	let mut http_response_builder = http::Response::builder()
		.status(status)
		.version(response.version());

	mem::swap(
		response.headers_mut(),
		http_response_builder
			.headers_mut()
			.expect("http::response::Builder is usable"),
	);

	let limit = self
		.services
		.config
		.network
		.http
		.max_response_size;

	let body = read_response_capped(response, limit)
		.await
		.map_err(|e| {
			err!(BadServerResponse(warn!(
				"Failed reading response from appservice \"{}\" at {dest}: {e}",
				registration.id
			)))
		})?;

	if !status.is_success() {
		debug_error!("Appservice response bytes: {:?}", string_from_bytes(&body));
		return Err!(BadServerResponse(warn!(
			"Appservice \"{}\" returned unsuccessful HTTP response {status} at {dest}",
			registration.id
		)));
	}

	let response = T::IncomingResponse::try_from_http_response(
		http_response_builder
			.body(body.as_ref())
			.expect("reqwest body is valid http body"),
	);

	response.map(Some).map_err(|e| {
		err!(BadServerResponse(warn!(
			"Appservice \"{}\" returned invalid/malformed response bytes {dest}: {e}",
			registration.id
		)))
	})
}

/// Builds the request sent to an appservice, with its token in the query too.
///
/// Appservices written for older versions of the specification read the token
/// there. The query is encoded, so a token of any characters arrives whole.
pub(super) fn with_access_token(
	request: http::Request<Bytes>,
	hs_token: &str,
) -> Result<Request> {
	let mut request = Request::try_from(request)?;

	request
		.url_mut()
		.query_pairs_mut()
		.append_pair("access_token", hs_token);

	Ok(request)
}
