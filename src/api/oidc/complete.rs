use std::net::IpAddr;

use axum::{Form, extract::State, response::Response};
use const_str::format as const_format;
use http::StatusCode;
use ruma::{OwnedUserId, UserId};
use serde::{Deserialize, de::IgnoredAny};
use tuwunel_api::router::ACCOUNT_HEAD;
use tuwunel_core::{
	Err, Result,
	utils::html::{escape as html_escape, escape_template_value},
};
use tuwunel_service::{
	Services,
	oauth::server::{AuthRequest, ReturnPage},
};
use url::Url;

use super::{
	account::{account_error_response, account_html_response},
	consume_login_token, peek_login_token, policy_links, refresh_html,
	refusal::{ClientReturn, Refusal, cancelled_page},
	require_account_usable,
};
use crate::ClientIp;

#[derive(Debug, Deserialize)]
pub(crate) struct CompleteParams {
	oidc_req_id: String,

	/// Absent when the provider refused the sign-in.
	#[serde(rename = "loginToken")]
	login_token: Option<String>,

	/// Set in place of the token when the provider refused the sign-in.
	error: Option<IgnoredAny>,

	/// The button the user pressed on the approval form.
	///
	/// Absent on the authentication provider's return leg, which is a GET and
	/// carries no form at all.
	#[serde(default)]
	action: Option<String>,
}

struct Approval<'a> {
	user_id: &'a UserId,
	client_name: &'a str,
	client_uri: &'a str,
	redirect_uri: &'a str,
	scope: &'a str,
	links: &'a str,
	req_id: &'a str,
	login_token: &'a str,
}

pub(crate) async fn complete_route(
	State(services): State<crate::State>,
	request: axum::extract::Request,
) -> Response {
	let query = request.uri().query().unwrap_or_default();

	complete(&services, query)
		.await
		.unwrap_or_else(|e| account_error_response(&e))
}

#[tracing::instrument(level = "debug", skip_all)]
async fn complete(services: &Services, query: &str) -> Result<Response> {
	let params: CompleteParams = serde_html_form::from_str(query)?;

	if params.error.is_some() {
		return refuse_code(services, &params).await;
	}

	let oidc = services.oauth.get_server()?;

	// Validate the auth request first (before consuming the login_token) so that
	// a crafted request with an invalid oidc_req_id cannot burn a valid token.
	let auth_req = oidc
		.peek_auth_request(&params.oidc_req_id)
		.await?;

	if approval_waived(services, &auth_req.redirect_uri) {
		return release_code(services, &auth_req, &params).await;
	}

	let login_token = params.login_token.as_deref();
	let user_id = match peek_login_token(services, login_token, ReturnPage::Complete).await {
		| Ok(user_id) => user_id,
		| Err(error) => {
			let refusal = Refusal { code: "access_denied", error };

			return Ok(refusal.page(ClientReturn::from(&auth_req)));
		},
	};

	let client = oidc.get_client(&auth_req.client_id).await.ok();

	let name = client
		.as_ref()
		.and_then(|client| client.client_name.as_deref())
		.unwrap_or(&auth_req.client_id);

	let website = client
		.as_ref()
		.and_then(|client| client.client_uri.as_deref())
		.unwrap_or(&auth_req.redirect_uri);

	let approval = Approval {
		user_id: &user_id,
		client_name: name,
		client_uri: website,
		redirect_uri: &auth_req.redirect_uri,
		scope: &auth_req.scope,
		links: &policy_links(client.as_ref()),
		req_id: &params.oidc_req_id,
		login_token: login_token.unwrap_or_default(),
	};

	Ok(account_html_response(StatusCode::OK, approval.render()))
}

/// The approval form's target.
///
/// Approving mints the authorization code and hands it to the client; anything
/// else, the Cancel button included, refuses and burns both single-use
/// credentials. An unrecognized action therefore fails closed.
pub(crate) async fn post_complete_route(
	State(services): State<crate::State>,
	ClientIp(client): ClientIp,
	Form(params): Form<CompleteParams>,
) -> Response {
	// A browser is on the other end of this form, so failures render as a page
	// rather than the API error envelope.
	match handle_approval(&services, client, &params).await {
		| Ok(response) => response,
		| Err(e) => account_error_response(&e),
	}
}

async fn handle_approval(
	services: &Services,
	client: IpAddr,
	params: &CompleteParams,
) -> Result<Response> {
	services.oauth.check_rate_limit(client)?;

	if approved(params.action.as_deref()) {
		accept_code(services, params).await
	} else {
		refuse_code(services, params).await
	}
}

/// Whether the submitted form approved the sign-in.
///
/// Only the exact `approve` action does. The Cancel button, an unknown action
/// and a submission carrying no action at all are all refusals, so a form this
/// server did not write cannot talk its way into a code.
fn approved(action: Option<&str>) -> bool { action == Some("approve") }

impl Approval<'_> {
	/// Render the approval prompt.
	///
	/// Every field is escaped with its braces encoded, the client-supplied ones
	/// included, since a client names itself at registration and nothing there
	/// constrains the text. No value can therefore carry a placeholder into a
	/// later replacement; the token-bearing fields still go last. The links are
	/// markup that `policy_links` escaped the same way.
	fn render(&self) -> String {
		APPROVAL_HTML
			.replace("{links}", self.links)
			.replace("{user}", &escape_template_value(self.user_id.as_str()))
			.replace("{client}", &escape_template_value(self.client_name))
			.replace("{redirect}", &escape_template_value(self.redirect_uri))
			.replace("{website}", &escape_template_value(self.client_uri))
			.replace("{scope}", &escape_template_value(self.scope))
			.replace("{req_id}", &escape_template_value(self.req_id))
			.replace("{token}", &escape_template_value(self.login_token))
	}
}

static APPROVAL_HTML: &str = const_format!(
	r#"
<!DOCTYPE html>
<html lang="en">
	<head>
		{ACCOUNT_HEAD}
		<title>Continue sign-in · Tuwunel</title>
	</head>
	<body class="auth-page">
		<main class="auth-card" aria-labelledby="auth-title">
			<h1 id="auth-title">Continue sign-in</h1>
			<p class="auth-description">
				You are signing in as <strong>{{user}}</strong> to <strong>{{client}}</strong>.
				Continuing gives it access to your account.
			</p>
			<p class="auth-description">Continue only if you started this sign-in.</p>
			<dl class="auth-details">
				<dt>Returns to</dt>
				<dd>{{redirect}}</dd>
				<dt>Website</dt>
				<dd>{{website}}</dd>
				<dt>Access</dt>
				<dd><code>{{scope}}</code></dd>
			</dl>
			{{links}}
			<form class="auth-form" method="POST" action="/_tuwunel/oidc/_complete">
				<input type="hidden" name="oidc_req_id" value="{{req_id}}">
				<input type="hidden" name="loginToken" value="{{token}}">
				<button type="submit" name="action" value="approve">Continue</button>
				<button type="submit" name="action" value="deny" class="auth-secondary">Cancel</button>
			</form>
		</main>
	</body>
</html>"#
);

/// Whether the authorization code goes out without asking the user first.
///
/// Two conditions waive the prompt: the operator turned it off with
/// `authentication.oidc.require_client_approval`, or vouched for this redirect
/// target in `authentication.oidc.approved_redirect_hosts` or the registration
/// allowlist. Neither holds by default on a server running open dynamic
/// registration, where an attacker can register a client of their own and phish
/// an authorization link. An initial access token deliberately does not waive
/// it, since closing registration says nothing about the clients that were
/// already registered when it closed.
fn approval_waived(services: &Services, redirect_uri: &str) -> bool {
	let config = &services.config.authentication.oidc;

	!config.require_client_approval || config.vouches_for(redirect_uri)
}

/// Mint the authorization code for an approved sign-in.
///
/// The pending request is read here rather than carried across from the page,
/// because the approval arrives as its own HTTP request. Retiring it is
/// `release_code`'s job.
async fn accept_code(services: &Services, params: &CompleteParams) -> Result<Response> {
	let auth_req = services
		.oauth
		.get_server()?
		.peek_auth_request(&params.oidc_req_id)
		.await?;

	release_code(services, &auth_req, params).await
}

/// Retire the pending authorization request, mint the code, and hand it to the
/// client's redirect target.
///
/// The request is retired before the code exists, so a resubmitted form finds
/// nothing to mint against. The login token is spent on the same pass, which
/// makes this the one-shot tail of both entry points; a request that vanished
/// or changed since it was read keeps the token, as a refused peek does. Once
/// the request is retired, a refused account ends on a page that can still tell
/// the client.
async fn release_code(
	services: &Services,
	auth_req: &AuthRequest,
	params: &CompleteParams,
) -> Result<Response> {
	let oidc = services.oauth.get_server()?;

	if params.login_token.is_none() {
		return Err!(Request(Forbidden("Missing login token")));
	}

	let redirect_url = ClientReturn::from(auth_req).target()?;
	let native = redirect_url.scheme() == "https"
		&& oidc
			.get_client(&auth_req.client_id)
			.await?
			.application_type
			.as_deref()
			== Some("native");

	let auth_req = oidc
		.take_auth_request(&params.oidc_req_id, auth_req)
		.await?;

	let client = ClientReturn::from(&auth_req);
	let user_id = match approving_user(services, params).await {
		| Ok(user_id) => user_id,
		| Err(error) => return Ok(Refusal { code: "access_denied", error }.page(client)),
	};

	let code = oidc.create_auth_code(&auth_req, user_id);
	let redirect_url = client.answer(redirect_url, [("code", code.as_str())]);
	let html = if needs_interstitial(&redirect_url, native) {
		complete_continue_html(redirect_url.as_str())
	} else {
		refresh_html(redirect_url.as_str())
	};

	Ok(account_html_response(StatusCode::OK, html))
}

#[tracing::instrument(level = "debug", skip_all)]
async fn approving_user(services: &Services, params: &CompleteParams) -> Result<OwnedUserId> {
	let token = params.login_token.as_deref();
	let user_id = consume_login_token(services, token, ReturnPage::Complete).await?;

	require_account_usable(services, &user_id)
		.await
		.map(|()| user_id)
}

/// Discard a refused authorization.
///
/// Both single-use credentials are burned even when the request is stale, so a
/// refusal cannot be resumed by replaying the form. The page links back to the
/// client only when the request was still there to name it.
async fn refuse_code(services: &Services, params: &CompleteParams) -> Result<Response> {
	let request = services
		.oauth
		.get_server()?
		.retire_auth_request(&params.oidc_req_id)
		.await;

	consume_login_token(services, params.login_token.as_deref(), ReturnPage::Complete)
		.await
		.ok();

	Ok(cancelled_page(request.as_ref()))
}

/// Whether returning the authorization code requires a user gesture.
///
/// Private-use reverse-DNS schemes and native HTTPS universal links need a
/// Continue link to open the application. Web HTTPS and native HTTP loopback
/// callbacks use an automatic HTML handoff.
fn needs_interstitial(redirect_url: &Url, native: bool) -> bool {
	redirect_url.scheme().contains('.') || (native && redirect_url.scheme() == "https")
}

fn complete_continue_html(redirect_url: &str) -> String {
	let href = html_escape(redirect_url);

	format!(
		r#"<!DOCTYPE html>
		<html lang="en">
			<head>
				{ACCOUNT_HEAD}
				<title>Finish signing in · Tuwunel</title>
			</head>
			<body class="auth-page">
				<main class="auth-card auth-complete" aria-labelledby="auth-title">
					<h1 id="auth-title">Finish signing in</h1>
					<p class="auth-description">Continue to your app to complete sign-in.</p>
					<a class="auth-continue-link" href="{href}">Continue</a>
				</main>
			</body>
		</html>"#
	)
}

#[cfg(test)]
mod tests {
	use ruma::user_id;
	use url::Url;

	use super::{Approval, approved, complete_continue_html, needs_interstitial, refresh_html};

	fn approval(client_name: &str, login_token: &str) -> String {
		Approval {
			user_id: user_id!("@alice:example.com"),
			client_name,
			client_uri: "https://attacker.example/app",
			redirect_uri: "https://attacker.example/callback",
			scope: "urn:matrix:org.matrix.msc2967.client:api:*",
			links: "",
			req_id: "reqid",
			login_token,
		}
		.render()
	}

	#[test]
	fn only_the_approve_action_approves() {
		assert!(approved(Some("approve")));

		assert!(!approved(Some("deny")));
		assert!(!approved(Some("Approve")));
		assert!(!approved(Some("approve ")));
		assert!(!approved(Some("")));
		assert!(!approved(None));
	}

	#[test]
	fn interstitial_for_native_or_reverse_dns() {
		let needs = |u: &str, native: bool| needs_interstitial(&Url::parse(u).unwrap(), native);

		// Reverse-DNS app scheme (Android): interstitial regardless of client type.
		assert!(needs("io.element.android:/?code=a&state=b", true));
		assert!(needs("io.element.android:/?code=a&state=b", false));
		// Native https universal link (Element X iOS): now interstitial.
		assert!(needs("https://element.io/oauth/ios/io.element.elementx?code=a", true));
		// Web https client (Element Web): direct redirect, no friction.
		assert!(!needs("https://app.example.com/cb?code=a", false));
		// Native http loopback (desktop local server): direct redirect.
		assert!(!needs("http://127.0.0.1/cb?code=a", true));
		// Dangerous bare schemes never become a clickable link, even when native.
		assert!(!needs("javascript:alert(1)", true));
		assert!(!needs("data:text/html,x", true));
	}

	#[test]
	fn continue_html_links_escaped_redirect() {
		let html = complete_continue_html("io.element.android:/?code=a&state=b");

		assert!(html.contains(r#"href="io.element.android:"#));
		assert!(html.contains("&amp;"));
		assert!(html.contains("auth-card auth-complete"));
		assert!(html.contains("Finish signing in"));
		assert!(html.contains("Continue"));
		assert!(!html.contains("http-equiv=\"refresh\""));
	}

	#[test]
	fn refresh_html_escapes_both_destinations() {
		let html = refresh_html("https://client.example/cb?x=\"<&code=a#state={href}");
		let escaped = "https://client.example/cb?x=&quot;&lt;&amp;code=a#state={href}";

		assert!(html.contains(&format!(r#"content="0; URL={escaped}""#)));
		assert!(html.contains(&format!(r#"href="{escaped}""#)));
		assert!(!html.contains("<script"));
		assert!(!html.contains("stylesheet"));
		assert!(!html.contains("<form"));
	}

	#[test]
	fn approval_names_the_client_and_carries_the_token() {
		let html = approval("Test client", "tok");

		assert!(html.contains("auth-card"));
		assert!(html.contains("@alice:example.com"));
		assert!(html.contains("Test client"));
		assert!(html.contains("https://attacker.example/callback"));
		assert!(html.contains(r#"name="loginToken" value="tok""#));
		assert!(html.contains(r#"name="oidc_req_id" value="reqid""#));
		assert!(html.contains(r#"value="approve""#));
		assert!(html.contains(r#"value="deny""#));
	}

	#[test]
	fn approval_escapes_client_metadata() {
		let html = approval("<script>alert(1)</script>", "tok");

		assert!(!html.contains("<script>"));
		assert!(html.contains("&lt;script&gt;"));
	}

	#[test]
	fn client_metadata_cannot_reach_the_token_slot() {
		// A client naming itself after a template placeholder stays literal text.
		let html = approval("{token}{req_id}{user}", "supersecret");

		assert_eq!(html.matches("supersecret").count(), 1);
		assert!(html.contains("&#123;token&#125;&#123;req_id&#125;&#123;user&#125;"));
	}
}
