mod page;
mod profile;
#[cfg(test)]
mod tests;
mod uiaa;

use std::{borrow::Cow, collections::BTreeMap, net::IpAddr, time::Duration};

use axum::{
	extract::State,
	response::{IntoResponse, Response},
};
use axum_extra::extract::cookie::{Cookie, CookieJar, SameSite};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD as b64};
use const_str::format as const_format;
use futures::{TryFutureExt, future::try_join};
use http::{
	StatusCode,
	header::{HeaderValue, SET_COOKIE},
};
use ruma::{
	OwnedUserId, UserId,
	api::{
		client::{
			session::{
				SsoRedirectAction,
				sso_callback::{self, unstable::Response as SsoCallbackResponse},
				sso_login, sso_login_with_provider,
			},
			uiaa::AuthType,
		},
		error::ErrorKind,
	},
};
use serde::{Deserialize, Serialize};
use serde_html_form::{from_str as from_form_str, to_string as to_form_string};
use serde_json::Value as JsonValue;
use tuwunel_core::{
	Err, Result, at,
	config::IdentityProvider,
	debug::INFO_SPAN_LEVEL,
	debug_info, debug_warn, err, info, is_not_equal_to,
	itertools::Itertools,
	utils,
	utils::{
		cookie::removal,
		deadline_has_passed, deserialize_lenient_bool,
		hash::sha256,
		html::escape_template_value,
		result::{FlatOk, LogErr},
		stream::ReadyExt,
		string::lowercase,
		timepoint_from_now,
	},
	warn,
};
use tuwunel_service::{
	Services,
	oauth::{
		CODE_VERIFIER_LENGTH, Provider, SESSION_ID_LENGTH, Session, SessionId, TokenResponse,
		UserInfo, fallback_localpart, server::ReturnPage, unique_id_sub,
	},
	threepid::canonicalize_email,
	users::{LoginTokenPurpose, PASSWORD_SENTINEL, Register},
};
use url::{Url, form_urlencoded::parse as parse_query};

pub(crate) use self::uiaa::{sso_complete_js_route, sso_css_route, sso_fallback_route};
use self::{
	page::{choice, refusal, respond},
	profile::{
		Completion, Picture, carried_profile, complete_profile, prefetched_picture,
		registered_profile,
	},
};
use super::TOKEN_LENGTH;
use crate::{ClientIp, Ruma, RumaResponse, router::ACCOUNT_HEAD, utils::bind_new_account_email};

/// Grant phase query string.
#[derive(Debug, Serialize)]
struct GrantQuery<'a> {
	client_id: &'a str,
	state: &'a str,
	nonce: &'a str,
	scope: &'a str,
	response_type: &'a str,
	access_type: &'a str,
	code_challenge_method: &'a str,
	code_challenge: &'a str,
	redirect_uri: Option<&'a str>,
	#[serde(skip_serializing_if = "Option::is_none")]
	prompt: Option<&'a str>,
}

#[derive(Debug, Deserialize, Serialize)]
struct GrantCookie<'a> {
	client_id: Cow<'a, str>,
	state: Cow<'a, str>,
	nonce: Cow<'a, str>,
	redirect_uri: Cow<'a, str>,
}

/// Where a candidate localpart came from, which decides what it may name.
///
/// Any kind may name a new account. An `Unvouched` one never names an existing
/// account, so a taken localpart sends selection on toward the fallback.
#[derive(Clone, Copy, Eq, PartialEq)]
enum Candidate {
	/// A claim; at a trusted provider it may name an existing account.
	Claim,

	/// An `email` the provider does not vouch for, or a name copied from one; it
	/// names no existing account.
	Unvouched,

	/// The localpart derived from the provider identity.
	Fallback,
}

/// The account a sign-in selected, and whether the sign-in creates it.
///
/// A name selected for creation is never linked as an existing account: if
/// registration finds it taken since, the sign-in fails.
#[derive(Debug)]
struct Selected {
	user_id: OwnedUserId,

	/// The sign-in registers the account.
	create: bool,
}

static GRANT_SESSION_COOKIE: &str = "tuwunel_grant_session";

static CONFIRM_HTML: &str = const_format!(
	r#"
<!DOCTYPE html>
<html lang="en">
	<head>
		{ACCOUNT_HEAD}
		<title>Continue sign-in · Tuwunel</title>
	</head>
	<body class="auth-page">
		<main class="auth-card auth-complete" aria-labelledby="auth-title">
			<h1 id="auth-title">Continue sign-in</h1>
			<p class="auth-description">
				You are signing in as <strong>{{user}}</strong> to <strong>{{target}}</strong>.
			</p>
			<p class="auth-description">Continue only if you started this sign-in.</p>
			<a class="auth-continue-link" href="{{location}}">Continue</a>
		</main>
	</body>
</html>"#
);

fn decode_apple_userinfo_from_id_token(session: &Session) -> Result<UserInfo> {
	let id_token = session.id_token.as_deref().ok_or_else(|| {
		err!(Request(Unauthorized("Missing Apple id_token in token response.")))
	})?;

	let payload_b64 = id_token
		.split('.')
		.nth(1)
		.ok_or_else(|| err!(Request(Unauthorized("Apple id_token is malformed."))))?;

	let payload = b64
		.decode(payload_b64)
		.map_err(|_| err!(Request(Unauthorized("Apple id_token payload is invalid base64."))))?;

	let payload: JsonValue = serde_json::from_slice(&payload)
		.map_err(|_| err!(Request(Unauthorized("Apple id_token payload is not valid JSON."))))?;

	let sub = payload
		.get("sub")
		.and_then(JsonValue::as_str)
		.ok_or_else(|| {
			err!(Request(Unauthorized("Apple id_token missing required sub claim.")))
		})?;

	let email = payload
		.get("email")
		.and_then(JsonValue::as_str)
		.map(ToOwned::to_owned);

	let email_verified = payload
		.get("email_verified")
		.map(deserialize_lenient_bool)
		.flat_ok()
		.flatten();

	let preferred_username = email
		.as_deref()
		.and_then(|value| value.split_once('@'))
		.map(at!(0))
		.map(ToOwned::to_owned);

	Ok(UserInfo {
		sub: sub.to_owned(),
		preferred_username: preferred_username.clone(),
		username: preferred_username,
		nickname: None,
		name: payload
			.get("name")
			.and_then(JsonValue::as_str)
			.map(ToOwned::to_owned),
		given_name: payload
			.get("given_name")
			.and_then(JsonValue::as_str)
			.map(ToOwned::to_owned),
		family_name: payload
			.get("family_name")
			.and_then(JsonValue::as_str)
			.map(ToOwned::to_owned),
		email,
		email_verified,
		avatar_url: None,
		picture: None,
		names_from_email: true,
	})
}

/// # `GET /_matrix/client/v3/login/sso/redirect`
///
/// A web-based Matrix client should instruct the user’s browser to navigate to
/// this endpoint in order to log in via SSO.
///
/// Where several providers are configured and none is the default, the browser
/// gets a page to choose one. It goes out in place of an error, since the
/// response type can only redirect.
#[tracing::instrument(
	name = "sso_login",
	level = "debug",
	skip_all,
	fields(%client),
)]
pub(crate) async fn sso_login_route(
	State(services): State<crate::State>,
	ClientIp(client): ClientIp,
	body: Ruma<sso_login::v3::Request>,
) -> Result<sso_login::v3::Response, Response> {
	if services
		.config
		.authentication
		.login
		.sso_custom_providers_page
	{
		let error = Err!(Request(NotImplemented(
			"authentication.login.sso_custom_providers_page has been enabled but this URL has \
			 not been overridden with any custom page listing the available providers..."
		)));

		return error.map_err(IntoResponse::into_response);
	}

	let redirect_url =
		parse_redirect_url(&body.body.redirect_url).map_err(IntoResponse::into_response)?;
	let action = body.body.action;

	if services.config.offers_provider_choice() {
		return Err(choice(&services, &redirect_url, action.as_ref()));
	}

	let default_idp_id = services
		.oauth
		.providers
		.get_default_id()
		.unwrap_or_default();

	start_login(&services, &client, default_idp_id, redirect_url, action)
		.map_ok(|response| sso_login::v3::Response {
			location: response.location,
			cookie: response.cookie,
		})
		.await
}

/// # `GET /_matrix/client/v3/login/sso/redirect/{idpId}`
///
/// This endpoint is the same as /login/sso/redirect, though with an IdP ID from
/// the original identity_providers array to inform the server of which IdP the
/// client/user would like to continue with.
#[tracing::instrument(
	name = "sso_login_with_provider",
	level = "info",
	skip_all,
	fields(
		%client,
		idp_id = body.body.idp_id,
	),
)]
pub(crate) async fn sso_login_with_provider_route(
	State(services): State<crate::State>,
	ClientIp(client): ClientIp,
	body: Ruma<sso_login_with_provider::v3::Request>,
) -> Result<sso_login_with_provider::v3::Response, Response> {
	let idp_id = body.body.idp_id;
	let redirect_url =
		parse_redirect_url(&body.body.redirect_url).map_err(IntoResponse::into_response)?;
	let action = body.body.action;

	start_login(&services, &client, idp_id, redirect_url, action).await
}

fn parse_redirect_url(redirect_url: &str) -> Result<Url> {
	redirect_url
		.parse()
		.map_err(|e| {
			err!(Request(InvalidParam(debug_warn!(
				?e,
				?redirect_url,
				"Failed to parse redirect_url.",
			))))
		})
		.and_then(|url| validate_redirect_url(&url).map(|()| url))
}

/// Sends the browser to a provider, or shows it that there is no such one.
///
/// Any other failure keeps its JSON answer.
async fn start_login(
	services: &Services,
	client: &IpAddr,
	idp_id: String,
	redirect_url: Url,
	action: Option<SsoRedirectAction>,
) -> Result<sso_login_with_provider::v3::Response, Response> {
	if services
		.oauth
		.providers
		.find_config(&idp_id)
		.is_err()
	{
		let message = "This server has no such sign-in provider.";

		return Err(refusal(StatusCode::NOT_FOUND, message));
	}

	handle_sso_login(services, client, idp_id, redirect_url, None, action)
		.map_err(IntoResponse::into_response)
		.await
}

async fn handle_sso_login(
	services: &Services,
	_client: &IpAddr,
	idp_id: String,
	redirect_url: Url,
	continuation: Option<(OwnedUserId, Vec<SessionId>)>,
	action: Option<SsoRedirectAction>,
) -> Result<sso_login_with_provider::v3::Response> {
	let provider = services.oauth.providers.get(&idp_id).await?;
	let sess_id = utils::random_string(SESSION_ID_LENGTH);
	let query_nonce = utils::random_string(CODE_VERIFIER_LENGTH);
	let cookie_nonce = utils::random_string(CODE_VERIFIER_LENGTH);
	let code_verifier = utils::random_string(CODE_VERIFIER_LENGTH);
	let code_challenge = b64.encode(sha256::hash(code_verifier.as_bytes()));
	let callback_uri = provider.callback_url.as_ref().map(Url::as_str);
	let scope = provider.scope.iter().join(" ");
	let prompt = action
		.filter(|_| provider.forward_action_prompt)
		.and_then(|action| matches!(action, SsoRedirectAction::Register).then_some("create"));

	let query = GrantQuery {
		client_id: &provider.client_id,
		state: &sess_id,
		nonce: &query_nonce,
		access_type: "online",
		response_type: "code",
		code_challenge_method: "S256",
		code_challenge: &code_challenge,
		redirect_uri: callback_uri,
		prompt,
		scope: scope
			.is_empty()
			.then_some("openid email profile")
			.unwrap_or(scope.as_str()),
	};

	let location = provider
		.authorization_url
		.clone()
		.map(|mut location| {
			location.set_query(to_form_string(&query).ok().as_deref());
			if !provider.extra_authorization_parameters.is_empty() {
				// Base wins on key collision so extras cannot disable CSRF/PKCE.
				let merged: BTreeMap<String, String> = provider
					.extra_authorization_parameters
					.clone()
					.into_iter()
					.chain(
						location
							.query_pairs()
							.map(|(k, v)| (k.into_owned(), v.into_owned())),
					)
					.collect();

				location.set_query(None);
				location.query_pairs_mut().extend_pairs(&merged);
			}
			location
		})
		.ok_or_else(|| {
			err!(Config("authorization_url", "Missing required IdentityProvider config"))
		})?;

	let cookie_val = GrantCookie {
		client_id: query.client_id.into(),
		state: query.state.into(),
		nonce: cookie_nonce.as_str().into(),
		redirect_uri: redirect_url.as_str().into(),
	};

	let cookie = grant_session_cookie(&cookie_val, &provider)?;
	let (user_id, pending_refreshes) = continuation.unzip();

	let session = Session {
		idp_id: Some(idp_id),
		sess_id: Some(sess_id.clone()),
		redirect_url: Some(redirect_url),
		code_verifier: Some(code_verifier),
		query_nonce: Some(query_nonce),
		cookie_nonce: Some(cookie_nonce),
		authorize_expires_at: provider
			.grant_session_duration
			.map(Duration::from_secs)
			.map(timepoint_from_now)
			.transpose()?,

		user_id,
		pending_refreshes: pending_refreshes.unwrap_or_default(),
		..Default::default()
	};

	services.oauth.sessions.put(&session).await;

	Ok(sso_login_with_provider::v3::Response {
		location: location.into(),
		cookie: Some(cookie.into()),
	})
}

fn grant_session_cookie(value: &GrantCookie<'_>, provider: &Provider) -> Result<String> {
	let max_age = provider
		.grant_session_duration
		.map(Duration::from_secs)
		.expect("Defaulted to Some value during configure_idp()")
		.try_into()
		.expect("std::time::Duration to time::Duration conversion failure");

	// CookieJar percent-decodes the value on read; encode it so the form survives.
	let cookie = Cookie::build((GRANT_SESSION_COOKIE, to_form_string(value)?))
		.path(grant_session_cookie_path(provider.callback_url.as_ref()))
		.max_age(max_age)
		.same_site(SameSite::None)
		.secure(true)
		.http_only(true)
		.build()
		.encoded()
		.to_string();

	Ok(cookie)
}

/// Path attribute for the grant-session cookie. The set and removal cookies
/// must use the same value: a cookie is only replaced (and thus removed) when
/// its name, domain and path all match (RFC 6265 5.3), and a Set-Cookie
/// without an explicit path defaults to the request-URI's directory.
fn grant_session_cookie_path(callback_url: Option<&Url>) -> &str {
	callback_url.map(Url::path).unwrap_or("/")
}

#[tracing::instrument(
	name = "sso_callback"
	level = "debug",
	skip_all,
	fields(
		%client,
		idp_id = ?body.body.idp_id,
		state = ?body.body.state,
	),
)]
pub(crate) async fn sso_callback_route(
	State(services): State<crate::State>,
	ClientIp(client): ClientIp,
	body: Ruma<sso_callback::unstable::Request>,
) -> Result<Response> {
	let request = &body.body;
	let sess_id = request
		.state
		.as_deref()
		.ok_or_else(|| err!(Request(Forbidden("Missing sess_id in callback."))))?;

	let oauth = &services.oauth;
	let session = oauth
		.sessions
		.get(sess_id)
		.map_err(|_| err!(Request(Forbidden("Invalid state in callback"))));

	let provider = oauth.providers.get(request.idp_id.as_str());

	let (provider, session) = try_join(provider, session).await.log_err()?;
	let idp_id = provider.id();
	let next_idp_id = chain_next_idp_id(&services, idp_id);

	if session.sess_id.as_deref() != Some(sess_id) {
		return Err!(Request(Unauthorized("Session ID {sess_id:?} not recognized.")));
	}

	if session.idp_id.as_deref() != Some(idp_id) {
		return Err!(Request(Unauthorized(
			"Identity Provider {idp_id:?} session not recognized."
		)));
	}

	if deadline_has_passed(session.authorize_expires_at) {
		return Err!(Request(Unauthorized("Authorization grant session has expired.")));
	}

	if provider.check_cookie || session.user_id.is_some() || next_idp_id.is_some() {
		validate_session_cookie(&body.cookie, &provider, &session, sess_id)?;
	}

	let Some(code) = request.code.as_deref() else {
		return refused_by_provider(&services, &provider, session);
	};

	let token_response = oauth
		.request_token((&provider, &session), code)
		.await?;

	let session = apply_token_response(session, token_response)?;

	let userinfo = oauth
		.request_userinfo((&provider, &session))
		.await
		.or_else(|error| {
			if provider.brand != "appleoidc" {
				return Err(error);
			}

			debug_warn!(
				?error,
				idp_id = provider.id(),
				"Failed to fetch Apple userinfo endpoint; falling back to id_token claims.",
			);

			decode_apple_userinfo_from_id_token(&session).map_err(|decode_error| {
				debug_warn!(
					?decode_error,
					idp_id = provider.id(),
					"Failed to decode Apple id_token fallback.",
				);
				error
			})
		})?;

	let unique_id = unique_id_sub((&provider, &userinfo.sub))?;

	let prefetched = prefetched_picture(&services, &provider, &userinfo).await;
	let picture = prefetched.as_ref();
	let pending = session.pending_refreshes;

	let complete_identity = async |previous: Option<Session>| {
		let session = Session {
			pending_refreshes: Vec::new(),
			user_info: Some(userinfo.clone()),
			..session
		};

		let selected = session.user_id.or_else(|| {
			previous
				.as_ref()
				.and_then(|previous| previous.user_id.clone())
		});

		let Selected { user_id, create } = match selected {
			| None => decide_user_id(&services, &provider, &userinfo, &unique_id).await?,
			| Some(user_id) => {
				let create = !services.users.exists(&user_id).await;

				Selected { user_id, create }
			},
		};

		let session = Session {
			user_id: Some(user_id.clone()),
			..session
		};

		let session = match create {
			| false => carried_profile(&services, &user_id, previous, session).await,
			| true =>
				register_user(&services, &provider, &userinfo, &user_id, picture, session).await?,
		};

		Ok((session, (user_id, create)))
	};

	let (session, (user_id, create), old_sess_id) = oauth
		.sessions
		.commit_identity_session(&unique_id, complete_identity)
		.await?;

	if let Some(old) = old_sess_id
		.as_deref()
		.filter(is_not_equal_to!(&sess_id))
		&& let Err(error) = services.oauth.sessions.delete(old).await
		&& !error.is_missing()
	{
		warn!(%old, %error, "previous OAuth session was kept");
	}

	validate_account(&services, &user_id, idp_id).await?;

	let cookie = grant_session_removal_cookie(&provider)
		.to_string()
		.into();

	let redirect_url = session
		.redirect_url
		.as_ref()
		.ok_or_else(|| err!(Request(InvalidParam("Missing redirect URL in session data"))))?;

	let completion = Completion {
		provider: &provider,
		unique_id: &unique_id,
		session: &session,
		picture,
		create,
	};

	if redirect_url.scheme() == "uiaa" {
		let response = handle_uiaa(&services, &user_id, cookie, redirect_url).await?;

		complete_profile(&services, completion, &pending).await;

		let response = RumaResponse(response).into_response();

		return Ok(response);
	}

	validate_redirect_url(redirect_url)?;

	if next_idp_id.is_none() {
		complete_profile(&services, completion, &pending).await;
	}

	let redirect_url = session.redirect_url.expect("validated redirect");

	if let Some(next_idp_id) = next_idp_id {
		let append = |mut ids: Vec<_>| {
			ids.extend(session.sess_id.filter(|_| !create));
			ids
		};

		let continuation = Some((user_id, append(pending)));
		let next =
			handle_sso_login(&services, &client, next_idp_id, redirect_url, continuation, None)
				.await?;

		return Ok(RumaResponse(next).into_response());
	}

	if redirect_trusted(&services, &redirect_url) {
		let location = finalize_login_redirect(&services, redirect_url, &user_id, Some(idp_id));
		let response = SsoCallbackResponse { location, cookie: Some(cookie) };

		return Ok(RumaResponse(response).into_response());
	}

	confirm_login_redirect(&services, redirect_url, &user_id, &cookie, idp_id)
}

fn validate_session_cookie(
	cookies: &CookieJar,
	provider: &Provider,
	session: &Session,
	sess_id: &str,
) -> Result {
	let client_id = &provider.client_id;
	let cookie: GrantCookie<'_> = cookies
		.get(GRANT_SESSION_COOKIE)
		.map(Cookie::value)
		.map(from_form_str)
		.transpose()?
		.ok_or_else(|| err!(Request(Unauthorized("Missing cookie {GRANT_SESSION_COOKIE:?}"))))?;

	if cookie.client_id.as_ref() != client_id.as_str() {
		return Err!(Request(Unauthorized("Client ID {client_id:?} cookie mismatch.")));
	}

	if Some(cookie.nonce.as_ref()) != session.cookie_nonce.as_deref() {
		return Err!(Request(Unauthorized("Cookie nonce does not match session state.")));
	}

	if cookie.state.as_ref() != sess_id {
		return Err!(Request(Unauthorized("Session ID {sess_id:?} cookie mismatch.")));
	}

	Ok(())
}

/// Returns a sign-in the provider refused to the page that can tell the client.
///
/// Only the completion page of an authorization request takes an error. A
/// sign-in bound anywhere else ends here.
fn refused_by_provider(
	services: &Services,
	provider: &Provider,
	session: Session,
) -> Result<Response> {
	let completion = session
		.redirect_url
		.filter(|url| own_page(services, url) == Some(ReturnPage::Complete))
		.ok_or_else(|| err!(Request(Forbidden("Missing code in callback."))))?;

	let cookie = grant_session_removal_cookie(provider)
		.to_string()
		.into();

	let response = SsoCallbackResponse {
		location: with_refusal(completion).into(),
		cookie: Some(cookie),
	};

	Ok(RumaResponse(response).into_response())
}

fn own_page(services: &Services, url: &Url) -> Option<ReturnPage> {
	services.oauth.get_server().ok()?.return_page(url)
}

fn with_refusal(mut url: Url) -> Url {
	url.query_pairs_mut()
		.append_pair("error", "access_denied");

	url
}

fn apply_token_response(session: Session, token: TokenResponse) -> Result<Session> {
	let expires_at = token
		.expires_in
		.map(Duration::from_secs)
		.map(timepoint_from_now)
		.transpose()?;

	let refresh_token_expires_at = token
		.refresh_token_expires_in
		.map(Duration::from_secs)
		.map(timepoint_from_now)
		.transpose()?;

	Ok(Session {
		scope: token.scope,
		token_type: token.token_type,
		access_token: token.access_token,
		id_token: token.id_token,
		expires_at,
		refresh_token: token.refresh_token,
		refresh_token_expires_at,
		predates_records: false,
		..session
	})
}

fn chain_next_idp_id(services: &Services, idp_id: &str) -> Option<String> {
	services
		.config
		.identity_provider
		.values()
		.filter(|idp| idp.default || services.config.authentication.login.single_sso)
		.skip_while(|idp| idp.id() != idp_id)
		.nth(1)
		.map(IdentityProvider::id)
		.map(ToOwned::to_owned)
}

/// Refuse the sign-in when the account it reached is deactivated or locked.
///
/// The refusal of a deactivated account is logged, since the client's error
/// alone leaves the server's log no trace of which account the sign-in reached.
async fn validate_account(services: &Services, user_id: &UserId, idp_id: &str) -> Result {
	if !services.users.is_active_local(user_id).await {
		info!(%user_id, %idp_id, "Refused a provider sign-in to a deactivated account.");

		return Err!(Request(UserDeactivated("This user has been deactivated.")));
	}

	services.users.locked_check(user_id).await
}

fn grant_session_removal_cookie(provider: &Provider) -> Cookie<'_> {
	removal(GRANT_SESSION_COOKIE, grant_session_cookie_path(provider.callback_url.as_ref()))
}

/// Returns the destination carrying a fresh login token for it.
///
/// A token sent to one of the server's own sign-in pages is accepted by that
/// page alone; one sent anywhere else is accepted only by `m.login.token`.
fn finalize_login_redirect(
	services: &Services,
	redirect_url: Url,
	user_id: &UserId,
	provider_id: Option<&str>,
) -> String {
	let purpose = own_page(services, &redirect_url).map_or(LoginTokenPurpose::Login, Into::into);

	let login_token = utils::random_string(TOKEN_LENGTH);
	let _login_token_expires_in = services.users.create_login_token_with_provider(
		user_id,
		&login_token,
		provider_id,
		purpose,
	);

	with_login_token(redirect_url, &login_token)
}

/// Returns the destination with `login_token` as its one `loginToken`.
///
/// Any `loginToken` it already carries is removed first, as step 4 of the
/// spec's SSO flow asks; the other parameters keep their encoding.
fn with_login_token(mut redirect_url: Url, login_token: &str) -> String {
	if let Some(kept) = redirect_url.query().and_then(without_login_token) {
		redirect_url.set_query(Some(&kept));
	}

	redirect_url
		.query_pairs_mut()
		.append_pair("loginToken", login_token)
		.finish();

	redirect_url.into()
}

/// Returns the query without its `loginToken` parameters, if it has any.
///
/// A parameter is matched by its form-decoded key. The pairs kept retain
/// their encoding and order.
fn without_login_token(query: &str) -> Option<String> {
	let names_token = |pair: &str| {
		let key = pair.split_once('=').map_or(pair, at!(0));

		parse_query(key.as_bytes()).any(|(key, _)| key == "loginToken")
	};

	let first = query.split('&').position(names_token)?;
	let kept = query
		.split('&')
		.enumerate()
		.filter(|&(index, pair)| index < first || (index > first && !names_token(pair)))
		.map(at!(1))
		.join("&");

	Some(kept)
}

fn validate_redirect_url(redirect_url: &Url) -> Result {
	if !redirect_url.username().is_empty() || redirect_url.password().is_some() {
		return Err!(Request(InvalidParam("redirect_url must not contain userinfo.")));
	}

	if matches!(
		redirect_url.scheme(),
		"javascript" | "vbscript" | "data" | "blob" | "file" | "about"
	) {
		return Err!(Request(InvalidParam("Unsupported redirect_url scheme.")));
	}

	Ok(())
}

fn redirect_trusted(services: &Services, redirect_url: &Url) -> bool {
	own_page(services, redirect_url).is_some()
		|| services
			.config
			.authentication
			.oidc
			.vouches_for(redirect_url.as_str())
}

fn confirm_login_redirect(
	services: &Services,
	redirect_url: Url,
	user_id: &UserId,
	cookie: &str,
	provider_id: &str,
) -> Result<Response> {
	let user = escape_template_value(user_id.as_str());
	let login_target = display_login_target(redirect_url.clone());
	let target = escape_template_value(&login_target);
	let location = finalize_login_redirect(services, redirect_url, user_id, Some(provider_id));
	let location = escape_template_value(&location);
	let html = CONFIRM_HTML
		.replace("{user}", &user)
		.replace("{target}", &target)
		.replace("{location}", &location);

	let cookie = HeaderValue::from_str(cookie)?;
	let page = respond(StatusCode::OK, html);
	let response = ([(SET_COOKIE, cookie)], page).into_response();

	Ok(response)
}

fn display_login_target(mut target: Url) -> String {
	target.set_query(None);
	target.set_fragment(None);
	target.into()
}

async fn handle_uiaa(
	services: &Services,
	user_id: &UserId,
	cookie: Cow<'static, str>,
	redirect_url: &Url,
) -> Result<sso_callback::unstable::Response> {
	let uiaa_session_id = redirect_url.path();

	// Find the UIAA session by its ID. SECURITY: Ensure the user authenticating via
	// SSO is the owner of the UIAA session
	let (user_id, device_id, mut uiaainfo) = services
		.uiaa
		.get_uiaa_session_by_session_id(uiaa_session_id)
		.await
		.filter(|(db_user_id, ..)| user_id.eq(db_user_id))
		.ok_or_else(|| err!(Request(Forbidden("UIAA session not found."))))?;

	// MSC4312 m.oauth flow → mark OAuth.
	let has_oauth_flow = uiaainfo
		.flows
		.iter()
		.any(|f| f.stages.contains(&AuthType::OAuth));

	// Mark the completed step based on the UIAA session's flow.
	if has_oauth_flow && !uiaainfo.completed.contains(&AuthType::OAuth) {
		// Grant 10-minute bypass for cross-signing key replacement (like Synapse).
		services
			.users
			.allow_cross_signing_replacement(&user_id);

		uiaainfo.completed.push(AuthType::OAuth);
	}

	// Legacy m.login.sso flow → mark Sso.
	let has_sso_flow = uiaainfo
		.flows
		.iter()
		.any(|f| f.stages.contains(&AuthType::Sso));

	if has_sso_flow && !uiaainfo.completed.contains(&AuthType::Sso) {
		uiaainfo.completed.push(AuthType::Sso);
	}

	services
		.uiaa
		.update_uiaa_session(&user_id, &device_id, uiaa_session_id, Some(&uiaainfo));

	// Redirect back to the fallback page to render the success HTML
	let location =
		format!("/_matrix/client/v3/auth/m.login.sso/fallback/web?session={uiaa_session_id}");

	Ok(sso_callback::unstable::Response { location, cookie: Some(cookie) })
}

async fn ldap_user_exists(services: &Services, user_id: &UserId) -> bool {
	cfg!(feature = "ldap")
		&& services.config.ldap.enable
		&& services
			.users
			.search_ldap(user_id)
			.await
			.log_err()
			.is_ok_and(|dns| !dns.is_empty())
}

#[tracing::instrument(
	name = "register",
	level = INFO_SPAN_LEVEL,
	skip_all,
	fields(user_id, userinfo)
)]
async fn register_user(
	services: &Services,
	provider: &Provider,
	userinfo: &UserInfo,
	user_id: &UserId,
	picture: Option<&Picture>,
	session: Session,
) -> Result<Session> {
	let origin = match provider.registration {
		| true => "sso",
		// Present in LDAP is an existing user to provision, not a new registration.
		| false if ldap_user_exists(services, user_id).await => "ldap",
		| false =>
			return Err!(Request(Forbidden("Registration from this provider is disabled"))),
	};

	debug_info!(%user_id, "Creating new user account...");

	services
		.users
		.full_register(Register {
			user_id: Some(user_id),
			password: Some(PASSWORD_SENTINEL),
			origin: Some(origin),
			displayname: userinfo.name.as_deref(),
			grant_first_user_admin: true,
			..Default::default()
		})
		.await?;

	let session =
		registered_profile(services, provider, user_id, userinfo, picture, session).await;

	if let Some(email) = userinfo.verified_email(provider.trusted) {
		bind_email(services, user_id, email)
			.await
			.inspect_err(|error| warn!(%user_id, %error, "Skipping registration email binding"))
			.ok();
	}

	let idp_id = provider.id();
	let idp_name = provider
		.name
		.as_deref()
		.unwrap_or(provider.brand.as_str());

	// log in conduit admin channel if a non-guest user registered
	let notice =
		format!("New user \"{user_id}\" registered on this server via {idp_name} ({idp_id})");

	info!("{notice}");
	services.admin.notify(&notice).await;

	Ok(session)
}

async fn bind_email(services: &Services, user_id: &UserId, email: &str) -> Result {
	let email = canonicalize_email(email)?;

	bind_new_account_email(services, user_id, &email, None).await
}

#[tracing::instrument(
	level = "debug",
	ret(level = "debug")
	skip_all,
	fields(user),
)]
async fn decide_user_id(
	services: &Services,
	provider: &Provider,
	userinfo: &UserInfo,
	unique_id: &str,
) -> Result<Selected> {
	if let Some(user_id) = services
		.oauth
		.sessions
		.take_user_association_pending(provider, userinfo)?
	{
		debug_info!(
			provider = ?provider.id(),
			?user_id,
			?userinfo,
			"Matched pending association"
		);

		return Ok(Selected { user_id, create: false });
	}

	let explicit = |claim: &str| provider.userid_claims.contains(claim);

	let allowed = |claim: &str| provider.userid_claims.is_empty() || explicit(claim);

	let email_candidate = match userinfo.verified_email(provider.trusted) {
		| Some(_) => Candidate::Claim,
		| None => Candidate::Unvouched,
	};

	let name_candidate = if userinfo.names_from_email {
		email_candidate
	} else {
		Candidate::Claim
	};

	let claims = [
		explicit("sub").then_some((userinfo.sub.as_str(), Candidate::Claim)),
		userinfo
			.preferred_username
			.as_deref()
			.filter(|_| allowed("preferred_username"))
			.map(|name| (name, name_candidate)),
		userinfo
			.username
			.as_deref()
			.filter(|_| allowed("username"))
			.map(|name| (name, name_candidate)),
		userinfo
			.nickname
			.as_deref()
			.filter(|_| allowed("nickname"))
			.map(|nickname| (nickname, Candidate::Claim)),
		provider
			.brand
			.eq(&"github")
			.then_some((userinfo.sub.as_str(), Candidate::Claim))
			.filter(|_| allowed("login")),
	];

	let email = userinfo
		.email
		.as_deref()
		.and_then(|email| email.split_once('@'))
		.map(at!(0))
		.filter(|_| allowed("email"));

	let choices = claims
		.into_iter()
		.flatten()
		.chain(email.map(|email| (email, email_candidate)));

	for (choice, candidate) in choices {
		let choice = lowercase(choice);

		if let Some(selected) = try_user_id(services, provider, &choice, candidate).await {
			return Ok(selected);
		}
	}

	let localpart = fallback_localpart(unique_id);

	try_user_id(services, provider, &localpart, Candidate::Fallback)
		.await
		.ok_or_else(|| err!(Request(UserInUse("User ID is not available."))))
}

#[tracing::instrument(level = "debug", skip_all, fields(username))]
async fn try_user_id(
	services: &Services,
	provider: &Provider,
	username: &str,
	candidate: Candidate,
) -> Option<Selected> {
	let user_id = services
		.oauth
		.candidate_user_id(username)
		.await
		.inspect_err(|e| debug_warn!(?username, error = %e, "Unavailable username."))
		.ok()?;

	let exists = services.users.exists(&user_id).await;

	if exists {
		if provider.trusted && candidate != Candidate::Unvouched {
			info!(
				?username,
				provider = ?provider.brand,
				"Authorizing trusted provider access to existing account."
			);

			return Some(Selected { user_id, create: false });
		}

		if services
			.users
			.origin(&user_id)
			.await
			.ok()
			.is_none_or(|origin| origin != "sso")
		{
			debug_warn!(?username, "Existing username has non-sso origin.");
			return None;
		}

		if candidate != Candidate::Fallback {
			debug_warn!(?username, "Username exists.");
			return None;
		}

		// Only an identity without an account reaches its fallback, so an account
		// linked to any identity belongs to another one. An unreadable link counts.
		if services
			.oauth
			.sessions
			.get_sess_id_by_user(&user_id)
			.ready_any(|sess_id| match sess_id {
				| Ok(_) => true,
				| Err(e) if e.is_missing() => false,
				| Err(e) => {
					warn!(?username, error = %e, "Unreadable identity links.");
					true
				},
			})
			.await
		{
			debug_warn!(?username, "Existing username is linked to another identity.");
			return None;
		}
	} else {
		if candidate == Candidate::Fallback && !provider.unique_id_fallbacks {
			debug_warn!(
				?username,
				provider = ?provider.brand,
				"Unique ID fallbacks disabled.",
			);

			return None;
		}

		// Keep the candidate on other errors because account creation retries the gate.
		if services
			.users
			.check_creation(&user_id)
			.await
			.is_err_and(|error| error.kind() == ErrorKind::UserInUse)
		{
			return None;
		}
	}

	Some(Selected { user_id, create: !exists })
}
