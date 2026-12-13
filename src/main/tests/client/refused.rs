//! Refusal assertions for the tests that declare this module by path.
//!
//! It stands apart from the client harness so that only a binary declaring it
//! compiles it; the harness's other users stay free of its dead code. A binary
//! declaring it also declares `client/answered.rs`, whose status assertion runs
//! first.

use reqwest::{Response, StatusCode};
use serde_json::Value;
use tuwunel_core::Result;

use super::answered::answered;

/// Assert that a reply refused its request with this status and errcode, and
/// return the reply's body.
///
/// Both assertions include the request's URL and the body, which tells an
/// unexpected success or a different refusal apart from the one expected.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn refused(
	response: Response,
	status: StatusCode,
	errcode: &str,
) -> Result<Value> {
	let url = response.url().clone();
	let text = answered(response, status).await?;
	let body: Value = serde_json::from_str(&text)?;

	assert_eq!(body["errcode"], errcode, "{url}: {body}");

	Ok(body)
}
