use reqwest::{StatusCode, Url};
use tuwunel_core::Result;
use tuwunel_service::{oauth::server::AuthRequest, users::LoginTokenPurpose};

use super::{REDIRECT, STATE, Site, parameter, request, return_link};

#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn authorization(site: &Site<'_>) -> Result {
	faults_are_linked(site).await?;
	unknown_targets_are_not(site).await?;
	cancelling_is_linked(site).await?;
	a_provider_refusal_is_linked(site).await?;
	an_approval_without_a_token_spends_nothing(site).await?;
	refused_accounts_are_linked(site).await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn faults_are_linked(site: &Site<'_>) -> Result {
	let client_id = site.register_app().await?;
	let good = request(&client_id);
	let faults = [
		("response_type", None, "invalid_request"),
		("response_type", Some("token"), "unsupported_response_type"),
		("response_mode", Some("form_post"), "invalid_request"),
		("code_challenge", None, "invalid_request"),
		("code_challenge_method", Some("plain"), "invalid_request"),
		("idp_id", Some("nobody"), "invalid_request"),
		(
			"scope",
			Some("urn:matrix:client:device:A urn:matrix:client:device:B"),
			"invalid_scope",
		),
	];

	for (name, value, code) in faults {
		let query = altered(good, &[name], value.map(|value| (name, value)));
		let response = site.get("authorize", &query).await?;
		let link = return_link(name, response, StatusCode::BAD_REQUEST).await?;

		assert_reports(name, link.as_ref(), code);
	}

	Ok(())
}

fn altered<'a>(
	request: [(&'a str, &'a str); 7],
	without: &[&str],
	with: Option<(&'a str, &'a str)>,
) -> Vec<(&'a str, &'a str)> {
	request
		.into_iter()
		.filter(|(key, _)| !without.contains(key))
		.chain(with)
		.collect()
}

/// Nothing about a request can be sent to an address the client did not
/// register, whatever else is wrong with it.
#[tracing::instrument(level = "debug", skip_all)]
async fn unknown_targets_are_not(site: &Site<'_>) -> Result {
	let client_id = site.register_app().await?;
	let refused = [
		("unknown client", "client_id", Some("nobody"), StatusCode::NOT_FOUND),
		("no client", "client_id", None, StatusCode::BAD_REQUEST),
		(
			"other address",
			"redirect_uri",
			Some("https://app.example/other"),
			StatusCode::BAD_REQUEST,
		),
		("no address", "redirect_uri", None, StatusCode::BAD_REQUEST),
	];

	for (name, key, value, status) in refused {
		let good = request(&client_id);
		let query = altered(good, &[key, "response_type"], value.map(|value| (key, value)));
		let response = site.get("authorize", &query).await?;

		assert_eq!(return_link(name, response, status).await?, None, "{name}");
	}

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn cancelling_is_linked(site: &Site<'_>) -> Result {
	let client_id = site.register_app().await?;

	for mode in ["query", "fragment"] {
		let (req_id, token) = site.pending(&client_id, mode).await?;
		let form = [("oidc_req_id", req_id.as_str()), ("loginToken", &token), ("action", "deny")];

		let response = site.post("_complete", &form).await?;
		let link = return_link(mode, response, StatusCode::OK).await?;

		let answer = match mode {
			| "query" => link,
			| _ => link.as_ref().map(fragment_as_query).transpose()?,
		};

		assert_reports(mode, answer.as_ref(), "access_denied");

		let again = site.post("_complete", &form).await?;

		assert_eq!(return_link("repeated", again, StatusCode::OK).await?, None);
		assert!(spent(site, &token).await, "{mode}: the login token survived");
	}

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn a_provider_refusal_is_linked(site: &Site<'_>) -> Result {
	let req_id = pending_request(site).await?;
	let query = [("oidc_req_id", req_id.as_str()), ("error", "access_denied")];
	let response = site.get("_complete", &query).await?;
	let link = return_link("provider", response, StatusCode::OK).await?;

	assert_reports("provider", link.as_ref(), "access_denied");
	assert!(!waiting(site, &req_id).await?, "the refused request is still good");

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn an_approval_without_a_token_spends_nothing(site: &Site<'_>) -> Result {
	let req_id = pending_request(site).await?;
	let form = [("oidc_req_id", req_id.as_str()), ("action", "approve")];
	let response = site.post("_complete", &form).await?;
	let link = return_link("no token", response, StatusCode::FORBIDDEN).await?;

	assert_eq!(link, None, "an approval that decided nothing");
	assert!(waiting(site, &req_id).await?, "the request was spent");

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn pending_request(site: &Site<'_>) -> Result<String> {
	let client_id = site.register_app().await?;
	let (req_id, _) = site.pending(&client_id, "query").await?;

	Ok(req_id)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn waiting(site: &Site<'_>, req_id: &str) -> Result<bool> {
	let request = site
		.services
		.oauth
		.get_server()?
		.peek_auth_request(req_id)
		.await;

	Ok(request.is_ok())
}

/// Moves an answer from the fragment to the query, where the other mode has it.
///
/// The address must have kept the query it was registered with.
fn fragment_as_query(link: &Url) -> Result<Url> {
	let registered = Url::parse(REDIRECT)?;
	let fragment = link
		.fragment()
		.expect("an answer in the fragment");

	assert_eq!(link.query(), registered.query(), "fragment");

	Url::parse(&format!("{registered}&{fragment}")).map_err(Into::into)
}

/// An approval that fails tells the application, under the status the failure
/// always had.
///
/// A login token that ran out before the approval page was shown does too.
#[tracing::instrument(level = "debug", skip_all)]
async fn refused_accounts_are_linked(site: &Site<'_>) -> Result {
	let client_id = site.register_app().await?;
	let users = &site.services.users;
	let approve = async |name, token: &str, status| -> Result<Option<Url>> {
		let (req_id, _) = site.pending(&client_id, "query").await?;
		let form =
			[("oidc_req_id", req_id.as_str()), ("loginToken", token), ("action", "approve")];

		let response = site.post("_complete", &form).await?;

		return_link(name, response, status).await
	};

	let expired = approve("expired token", "none", StatusCode::FORBIDDEN).await?;

	users.set_locked(&site.user, &site.user);

	let token = site.login_token(LoginTokenPurpose::Complete);
	let locked = approve("locked account", &token, StatusCode::UNAUTHORIZED).await?;

	users.clear_locked(&site.user);

	let (req_id, _) = site.pending(&client_id, "query").await?;
	let query = [("oidc_req_id", req_id.as_str()), ("loginToken", "none")];
	let response = site.get("_complete", &query).await?;
	let unshown = return_link("no approval page", response, StatusCode::FORBIDDEN).await?;

	for (name, link) in [
		("expired token", expired),
		("locked account", locked),
		("no approval page", unshown),
	] {
		assert_reports(name, link.as_ref(), "access_denied");
	}

	unsafe_address_is_not_linked(site, &client_id).await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn unsafe_address_is_not_linked(site: &Site<'_>, client_id: &str) -> Result {
	let oidc = site.services.oauth.get_server()?;
	let (req_id, token) = site.pending(client_id, "query").await?;
	let request = oidc.peek_auth_request(&req_id).await?;
	let request = AuthRequest {
		redirect_uri: "javascript:alert(1)".to_owned(),
		..request
	};

	oidc.store_auth_request(&req_id, &request);

	let form = [("oidc_req_id", req_id.as_str()), ("loginToken", &token), ("action", "deny")];
	let response = site.post("_complete", &form).await?;

	assert_eq!(return_link("script address", response, StatusCode::OK).await?, None);

	Ok(())
}

fn assert_reports(name: &str, link: Option<&Url>, code: &str) {
	let link = link.unwrap_or_else(|| panic!("{name}: no link back"));
	let sent = |key| parameter(link, key);

	assert_eq!(link.host_str(), Some("app.example"), "{name}");
	assert_eq!(sent("error").as_deref(), Some(code), "{name}: {link}");
	assert_eq!(sent("state").as_deref(), Some(STATE), "{name}: {link}");
	assert_eq!(sent("existing").as_deref(), Some("a&b"), "{name}: {link}");
	assert!(sent("error_description").is_some_and(|text| !text.is_empty()), "{name}: {link}");
	assert_eq!(sent("code"), None, "{name}");
}

#[tracing::instrument(level = "debug", skip_all)]
async fn spent(site: &Site<'_>, token: &str) -> bool {
	site.services
		.users
		.peek_login_token(token, LoginTokenPurpose::Complete)
		.await
		.is_err()
}
