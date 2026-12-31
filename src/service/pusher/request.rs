use std::fmt::Debug;

use bytes::BytesMut;
use http::Response as HttpResponse;
use reqwest::{Error as ReqwestError, Response};
use ruma::api::{
	IncomingResponseExt, OutgoingRequest, OutgoingRequestExt, auth_scheme::AuthScheme,
	path_builder::PathBuilder,
};
use tuwunel_core::{
	Err, Result, debug_warn, err, error::error_chain, implement, trace, utils::string_from_bytes,
	warn,
};
use url::Url;

use crate::client::read_http_response;

#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn send_request<T>(&self, dest: &str, request: T) -> Result<T::IncomingResponse>
where
	T: OutgoingRequest + Debug + Send,
	for<'a> T::Authentication: AuthScheme<Input<'a> = ()>,
	for<'a> T::PathBuilder: PathBuilder<Input<'a> = ()>,
{
	let dest = if dest.contains(['?', '#']) {
		let parsed = Url::parse(dest).ok();

		warn!(
			gateway_host = parsed
				.as_ref()
				.and_then(|url| url.host_str())
				.unwrap_or("<invalid>"),
			has_query = dest.contains('?'),
			has_fragment = dest.contains('#'),
			"Push gateway URL carries a query string or fragment, which is not supported; the \
			 notification path is appended after it",
		);

		dest
	} else {
		let push_path = self
			.services
			.config
			.push
			.notification_path
			.trim_end_matches('/');

		let dest = dest.trim_end_matches('/');

		dest.strip_suffix(push_path).unwrap_or(dest)
	};

	trace!("Push gateway destination: {dest}");

	let http_request = request
		.try_into_http_request::<BytesMut>(dest, (), ())
		.map_err(|e| {
			err!(BadServerResponse(warn!(
				"Failed to find destination {dest} for push gateway: {e}"
			)))
		})?
		.map(BytesMut::freeze);

	let reqwest_request = reqwest::Request::try_from(http_request)?;

	self.services
		.client
		.check_url_host(reqwest_request.url())?;

	match self
		.services
		.client
		.pusher
		.execute(reqwest_request)
		.await
	{
		| Err(error) => handler_err(dest, error),
		| Ok(response) => self.handle_ok::<T>(dest, response).await,
	}
}

#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip_all)]
async fn handle_ok<T>(&self, dest: &str, response: Response) -> Result<T::IncomingResponse>
where
	T: OutgoingRequest,
{
	self.services
		.client
		.check_remote_addr(&response)?;

	let limit = self
		.services
		.config
		.network
		.http
		.max_response_size;

	let response = read_http_response(response, limit).await?;
	let status = response.status();
	let (parts, body) = response.into_parts();

	if !status.is_success() {
		debug_warn!(body = ?string_from_bytes(&body), "Push gateway response");
		return Err!(BadServerResponse(warn!(
			"Push gateway {dest} returned unsuccessful HTTP response: {status}"
		)));
	}

	T::IncomingResponse::try_from_http_response(HttpResponse::from_parts(parts, body.as_ref()))
		.map_err(|e| {
			err!(BadServerResponse(warn!("Push gateway {dest} returned invalid response: {e}")))
		})
}

fn handler_err<R>(dest: &str, error: ReqwestError) -> Result<R> {
	warn!(%dest, chain = %error_chain(&error), "Could not send request to pusher");
	Err(error.into())
}

#[cfg(test)]
mod tests {
	use http::Response as HttpResponse;
	use reqwest::Response;
	use ruma::api::{
		error::ErrorKind,
		push_gateway::send_event_notification::v1::{Device, Notification, Request},
	};
	use tuwunel_core::{Error, Result, config::Figment};

	use crate::test_utils::fixture;

	/// A push gateway is refused at a denied address, and when the address that
	/// answered is not known.
	///
	/// The first is refused by its URL, before anything is sent. The second
	/// answers as a gateway does, so only the missing address refuses it.
	#[tokio::test]
	async fn a_gateway_is_refused_by_its_address() -> Result {
		let Some(fixture) = fixture(Figment::new()).await? else {
			return Ok(());
		};

		let pusher = &fixture.services.pusher;
		let device = Device::new("app".to_owned(), "pushkey".to_owned());
		let request = Request::new(Notification::new(vec![device]));
		let forbidden = |error: Error| error.kind() == ErrorKind::Forbidden;

		let denied = pusher
			.send_request("http://127.0.0.1:9", request)
			.await;

		assert!(denied.is_err_and(forbidden));

		let answer = Response::from(HttpResponse::new(r#"{"rejected":[]}"#));
		let unknown = pusher
			.handle_ok::<Request>("http://gateway.example", answer)
			.await;

		assert!(unknown.is_err_and(forbidden));

		Ok(())
	}
}
