//! Extracts the client's `User-Agent` without ever refusing a request.
//!
//! A missing header and one outside the header's grammar both read as none,
//! so adding the extractor to a route adds no way for it to fail.

use std::convert::Infallible;

use axum::extract::FromRequestParts;
use axum_extra::headers::{HeaderMapExt, UserAgent as Header};
use http::request::Parts;

/// The client's `User-Agent`, when it sent one the header's grammar accepts.
///
/// A missing header and an unreadable one are both `None`, so a client is
/// never refused for what it sends here.
#[derive(Clone, Debug)]
pub struct UserAgent(
	/// The header as the client sent it.
	pub Option<Header>,
);

impl<S> FromRequestParts<S> for UserAgent
where
	S: Sync,
{
	type Rejection = Infallible;

	async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
		Ok(Self(parts.headers.typed_get()))
	}
}

impl UserAgent {
	/// The header's text, when the client sent a readable one.
	///
	/// It borrows the extracted header, and is `None` when the header was
	/// missing or unreadable.
	#[inline]
	#[must_use]
	pub fn as_str(&self) -> Option<&str> { self.0.as_ref().map(Header::as_str) }
}
