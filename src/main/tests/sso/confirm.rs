//! The confirmation page's way back to the client.
//!
//! Only a binary declaring it by path compiles it, so the other SSO tests stay
//! free of its dead code. A binary declaring it also declares the page reader.

use reqwest::{Response, StatusCode, Url};
use tuwunel_core::{Result, err};

use super::markup::attributes;

/// Continue from the confirmation page, as its user does.
///
/// Returns the address the browser is sent to, which carries the login token.
pub(crate) async fn proceed(page: Response) -> Result<Url> {
	assert_eq!(page.status(), StatusCode::OK, "the confirmation page");

	let html = page.text().await?;
	let address = attributes(&html, "href")
		.find(|href| href.contains("loginToken="))
		.ok_or_else(|| err!("no way back in {html}"))?;

	address.parse().map_err(Into::into)
}
