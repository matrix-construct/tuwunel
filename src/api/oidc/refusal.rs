use std::borrow::Cow;

use axum::response::Response;
use http::StatusCode;
use tuwunel_api::router::ACCOUNT_HEAD;
use tuwunel_core::{Err, Error, Result, err, implement, utils::html::escape};
use tuwunel_service::oauth::server::AuthRequest;
use url::{Url, form_urlencoded::Serializer};

use super::account::{account_html_response, account_refusal};

/// Where and how a client asked for the answer to its authorization request.
///
/// The address must be one the client registered; nothing here checks that.
#[derive(Clone, Copy)]
pub(super) struct ClientReturn<'a> {
	pub(super) redirect_uri: &'a str,
	pub(super) response_mode: Option<&'a str>,
	pub(super) state: Option<&'a str>,
}

/// A failed authorization request, under the code RFC 6749 §4.1.2.1 gives it.
pub(super) struct Refusal {
	pub(super) code: &'static str,
	pub(super) error: Error,
}

impl From<Error> for Refusal {
	fn from(error: Error) -> Self { Self { code: "invalid_request", error } }
}

impl Refusal {
	/// Shows the failure under its error's status, with a link that reports it
	/// to the client.
	///
	/// A fault of ours reaches neither the page nor the client in detail.
	pub(super) fn page(&self, client: ClientReturn<'_>) -> Response {
		let (code, message) = if self.error.status_code().is_client_error() {
			(self.code, Cow::Owned(self.error.sanitized_message()))
		} else {
			("server_error", Cow::Borrowed("An internal error occurred"))
		};

		let link = client.refused(code, &message);
		let page = html("Sign-in failed", &message, link.as_ref());

		account_refusal(&self.error, page)
	}
}

/// Shows that a sign-in was cancelled, with a link that tells the client.
///
/// A request already gone cannot name its client, so its page has no link.
pub(super) fn cancelled_page(request: Option<&AuthRequest>) -> Response {
	let link = request
		.map(ClientReturn::from)
		.and_then(|client| client.refused("access_denied", "The sign-in was cancelled"));

	let message = "Nothing was shared with the application.";
	let page = html("Sign-in cancelled", message, link.as_ref());

	account_html_response(StatusCode::OK, page)
}

impl<'a> From<&'a AuthRequest> for ClientReturn<'a> {
	fn from(request: &'a AuthRequest) -> Self {
		Self {
			redirect_uri: &request.redirect_uri,
			response_mode: request.response_mode.as_deref(),
			state: request.state.as_deref(),
		}
	}
}

#[implement(ClientReturn, params = "<'_>")]
fn refused(&self, code: &str, description: &str) -> Option<Url> {
	let pairs = [("error", code), ("error_description", description)];

	self.target()
		.map(|target| self.answer(target, pairs))
		.ok()
}

/// The client's address, when a page of ours may link to it.
///
/// That takes `http`, `https` or a scheme with a dot, as applications register
/// them. This leaves out schemes such as `javascript`, which run in the page.
#[implement(ClientReturn, params = "<'_>")]
pub(super) fn target(&self) -> Result<Url> {
	let url = Url::parse(self.redirect_uri)
		.map_err(|_| err!(Request(InvalidParam("Invalid redirect_uri"))))?;

	let scheme = url.scheme();

	if !matches!(scheme, "http" | "https") && !scheme.contains('.') {
		return Err!(Request(InvalidParam("Invalid redirect_uri scheme")));
	}

	Ok(url)
}

/// Adds an answer and the client's `state` to its address.
///
/// They go in the fragment when the request asked for that, and otherwise join
/// the query the address already has.
#[implement(ClientReturn, params = "<'_>")]
pub(super) fn answer<'a, Pairs>(&'a self, target: Url, pairs: Pairs) -> Url
where
	Pairs: IntoIterator<Item = (&'a str, &'a str)>,
{
	let state = self.state.map(|state| ("state", state));
	let pairs = pairs.into_iter().chain(state);

	if self.response_mode != Some("fragment") {
		return with_query(target, pairs);
	}

	let fragment = Serializer::new(String::new())
		.extend_pairs(pairs)
		.finish();

	with_fragment(target, &fragment)
}

fn with_query<'a>(mut url: Url, pairs: impl Iterator<Item = (&'a str, &'a str)>) -> Url {
	url.query_pairs_mut().extend_pairs(pairs);
	url
}

fn with_fragment(mut url: Url, fragment: &str) -> Url {
	url.set_fragment(Some(fragment));
	url
}

fn html(title: &str, message: &str, link: Option<&Url>) -> String {
	let message = escape(message);
	let link = link
		.map(|link| escape(link.as_str()))
		.map(|href| {
			format!(
				r#"<a class="auth-continue-link" href="{href}">Return to the application</a>"#
			)
		})
		.unwrap_or_default();

	format!(
		r#"<!DOCTYPE html>
		<html lang="en">
			<head>
				{ACCOUNT_HEAD}
				<title>{title} · Tuwunel</title>
			</head>
			<body class="auth-page">
				<main class="auth-card auth-complete" aria-labelledby="auth-title">
					<h1 id="auth-title">{title}</h1>
					<p class="auth-description">{message}</p>
					{link}
				</main>
			</body>
		</html>"#
	)
}
