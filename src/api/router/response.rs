use axum::response::{IntoResponse, Response};
use bytes::BytesMut;
use http_body_util::Full;
use ruma::api::{OutgoingResponse, OutgoingResponseExt, client::uiaa::UiaaResponse};
use tuwunel_core::Error;

/// Converts a typed Ruma response into an HTTP response.
///
/// Conversion failures return a Matrix error with HTTP status 500.
pub struct RumaResponse<T>(
	/// Typed response to serialize.
	pub T,
)
where
	T: OutgoingResponse;

impl From<Error> for RumaResponse<UiaaResponse> {
	fn from(t: Error) -> Self { Self(t.into()) }
}

impl<T> IntoResponse for RumaResponse<T>
where
	T: OutgoingResponse,
{
	fn into_response(self) -> Response {
		self.0
			.try_into_http_response::<BytesMut>()
			.map(|response| response.map(BytesMut::freeze).map(Full::new))
			.map_err(Error::from)
			.into_response()
	}
}
