//! The confirmation page and its way back to the client.
//!
//! Only a binary declaring it by path compiles it, so the other SSO tests stay
//! free of its dead code. A binary declaring it also declares the page reader.

use reqwest::{Client, Response, StatusCode, Url, header::LOCATION};
use tuwunel_core::{Result, err};

use super::markup::{attributes, unescape};

/// The confirmation page's form, as a browser reads it.
///
/// A test changes a field to send what the page did not offer.
#[derive(Clone, Debug)]
pub(crate) struct Confirmation {
	/// Where the form goes.
	pub(crate) action: Url,

	/// The hidden field that says who signs in.
	pub(crate) ticket: String,

	/// The hidden field with the address to return to.
	pub(crate) address: String,
}

/// Reads the form off the confirmation page.
///
/// The page shows who signs in and where, without the address's query, and links
/// nowhere but to this server.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn confirmation(page: Response, user: &str) -> Result<Confirmation> {
	assert_eq!(page.status(), StatusCode::OK, "the confirmation page");
	assert_policy(&page);

	let url = page.url().clone();
	let html = page.text().await?;
	let [ticket, address] = attributes(&html, "value")
		.collect::<Vec<_>>()
		.try_into()
		.map_err(|fields| err!("the form has the fields {fields:?}"))?;

	let action = attributes(&html, "action")
		.next()
		.ok_or_else(|| err!("no form in {html}"))?;

	let target = without_details(Url::parse(&address)?);
	let shown = [format!("@{user}:localhost"), target];

	assert!(emphasized(&html).eq(shown), "{html}");
	assert!(attributes(&html, "href").all(|href| href.starts_with("/_tuwunel/")), "{html}");
	assert!(html.contains(r#"method="POST""#), "{html}");

	let action = url.join(&action)?;

	Ok(Confirmation { action, ticket, address })
}

fn without_details(mut address: Url) -> String {
	address.set_query(None);
	address.set_fragment(None);
	address.into()
}

/// The text of every `strong` element, unescaped, in the page's order.
///
/// The page emphasizes what its user has to check.
fn emphasized(html: &str) -> impl Iterator<Item = String> {
	html.split("<strong>")
		.skip(1)
		.filter_map(|rest| rest.split("</strong>").next())
		.map(unescape)
}

/// Sends the form as a browser does.
///
/// The page allows no referrer, so browsers name the origin `null`.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn press(
	client: &Client,
	Confirmation { action, ticket, address }: &Confirmation,
) -> Result<Response> {
	client
		.post(action.clone())
		.header("Origin", "null")
		.form(&[("ticket", ticket), ("redirectUrl", address)])
		.send()
		.await
		.map_err(Into::into)
}

/// Reads where the page after the form sends the browser, with a login token.
///
/// It is no redirect, and its link leads where its refresh does.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn sent_on(page: Response) -> Result<Url> {
	assert_eq!(page.status(), StatusCode::OK, "the page after the form");
	assert_eq!(page.headers().get(LOCATION), None, "the page after the form");
	assert_policy(&page);

	let html = page.text().await?;
	let refreshed = attributes(&html, "content")
		.find_map(|content| {
			content
				.strip_prefix("0; URL=")
				.map(ToOwned::to_owned)
		})
		.ok_or_else(|| err!("no refresh in {html}"))?;

	assert!(attributes(&html, "href").any(|href| href == refreshed), "{html}");

	refreshed.parse().map_err(Into::into)
}

/// The page is not stored, names no referrer, and has a policy of its own
/// without `form-action`, which would stop the way back in some browsers.
pub(crate) fn assert_policy(page: &Response) {
	let header = |name| {
		page.headers()
			.get(name)
			.and_then(|value| value.to_str().ok())
			.unwrap_or_default()
	};

	let policy = header("content-security-policy");

	assert!(policy.contains("frame-ancestors 'none'"), "{policy}");
	assert!(!policy.contains("form-action"), "{policy}");
	assert_eq!(header("cache-control"), "no-store");
	assert_eq!(header("referrer-policy"), "no-referrer");
}
