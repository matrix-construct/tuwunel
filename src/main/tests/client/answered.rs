//! Status assertions for the tests that declare this module by path.
//!
//! It stands apart from the client harness so that only a binary declaring it
//! compiles it.

use reqwest::{Response, StatusCode};
use tuwunel_core::Result;

/// Assert that a reply has the expected status and return its body as text.
///
/// A status mismatch includes the request URL and reply body.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn answered(response: Response, status: StatusCode) -> Result<String> {
	let url = response.url().clone();
	let actual = response.status();
	let body = response.bytes().await?;

	assert_eq!(actual, status, "{url}: {}", String::from_utf8_lossy(&body));

	Ok(String::from_utf8(body.into())?)
}
