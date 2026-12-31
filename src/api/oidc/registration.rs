use axum::{
	Json,
	body::Body,
	extract::{State, rejection::JsonRejection},
	response::IntoResponse,
};
use http::{HeaderMap, Response, StatusCode, header::AUTHORIZATION};
use ruma::api::error::ErrorKind;
use serde_json::json;
use tuwunel_core::{Err, Result, debug_warn, info, utils::url::is_loopback};
use tuwunel_service::oauth::server::{DEVICE_CODE_GRANT, DcrRequest};
use url::Url;

use super::oauth_error;
use crate::ClientIp;

/// What a client is told of a body that is no metadata.
///
/// RFC 7591 allows only ASCII here, and the parser's own words can quote the
/// body.
const UNREADABLE: &str = "The body must be a JSON object of client metadata with members of the \
                          right types, sent as application/json";

/// RFC 7591 §3.2.2 client-registration error response.
#[derive(Debug)]
enum DcrError {
	Metadata(&'static str),
	RedirectUri(&'static str),
}

impl IntoResponse for DcrError {
	fn into_response(self) -> Response<Body> {
		let (error, description) = match self {
			| Self::Metadata(description) => ("invalid_client_metadata", description),
			| Self::RedirectUri(description) => ("invalid_redirect_uri", description),
		};

		oauth_error(StatusCode::BAD_REQUEST, error, description)
	}
}

pub(crate) async fn registration_route(
	State(services): State<crate::State>,
	ClientIp(client): ClientIp,
	headers: HeaderMap,
	body: Result<Json<DcrRequest>, JsonRejection>,
) -> Result<Response<Body>> {
	let oidc = services.oauth.get_server()?;
	services.oauth.check_rate_limit(client)?;
	let config = &services.config;

	// Initial access token (RFC 7591): gate registration when one is configured.
	let required_token = config
		.authentication
		.oidc
		.registration_access_token
		.as_str();

	if !required_token.is_empty() {
		let presented = headers
			.get(AUTHORIZATION)
			.and_then(|value| value.to_str().ok())
			.and_then(|value| value.strip_prefix("Bearer "));

		if presented != Some(required_token) {
			return Err!(Request(Forbidden(
				"A valid initial access token is required; this server has \
				 authentication.oidc.registration_access_token set"
			)));
		}
	}

	let Json(body) = match body {
		| Ok(body) => body,
		| Err(rejection) => {
			debug_warn!(%rejection, "Refused a client registration that could not be read.");

			return Ok(DcrError::Metadata(UNREADABLE).into_response());
		},
	};

	let require_client_uri = config
		.authentication
		.oidc
		.registration_require_client_uri;

	if let Err(error) = validate_client_metadata(&body, require_client_uri) {
		return Ok(error.into_response());
	}

	// Redirect allowlist (RFC 7591): every redirect_uri must name a listed host,
	// or a listed private-use scheme when it carries no host.
	if !config
		.authentication
		.oidc
		.registration_admits(&body.redirect_uris)
	{
		let refused = DcrError::RedirectUri(
			"A redirect_uri host or scheme is not in the registration allowlist",
		);

		return Ok(refused.into_response());
	}

	let reg = match oidc.register_client(body).await {
		| Err(error) if error.kind() == ErrorKind::TooLarge => {
			let refused = DcrError::Metadata("The client metadata exceeds the size limit");

			return Ok(refused.into_response());
		},
		| reg => reg?,
	};

	info!(
		"OIDC client registered: {} ({})",
		reg.client_id,
		reg.client_name.as_deref().unwrap_or("unnamed")
	);

	Ok((
		StatusCode::CREATED,
		Json(json!({
			"client_id": reg.client_id,
			"client_id_issued_at": reg.registered_at,
			"redirect_uris": reg.redirect_uris,
			"client_name": reg.client_name,
			"client_uri": reg.client_uri,
			"logo_uri": reg.logo_uri,
			"contacts": reg.contacts,
			"token_endpoint_auth_method": reg.token_endpoint_auth_method,
			"grant_types": reg.grant_types,
			"response_types": reg.response_types,
			"application_type": reg.application_type,
			"policy_uri": reg.policy_uri,
			"tos_uri": reg.tos_uri,
			"software_id": reg.software_id,
			"software_version": reg.software_version,
		})),
	)
		.into_response())
}

fn validate_client_metadata(body: &DcrRequest, require_client_uri: bool) -> Result<(), DcrError> {
	// MSC2966: redirect URIs and the `code` response type serve the code grant.
	let code_grant = body.grants("authorization_code");

	if code_grant && body.redirect_uris.is_empty() {
		return Err(DcrError::RedirectUri(
			"redirect_uris must not be empty for the authorization_code grant",
		));
	}

	let client_url = match body.client_uri.as_deref() {
		| Some(uri) => Some(parse_https(uri).ok_or(DcrError::Metadata(
			"client_uri must be an https URL with a host and no userinfo",
		))?),
		| None if require_client_uri => return Err(DcrError::Metadata("client_uri is required")),
		| None => None,
	};
	let base = client_url.as_ref().and_then(Url::host_str);

	for uri in [&body.logo_uri, &body.tos_uri, &body.policy_uri]
		.into_iter()
		.flatten()
	{
		match parse_https(uri).as_ref().and_then(Url::host_str) {
			| Some(host) if shares_base(host, base) => {},
			| Some(_) =>
				return Err(DcrError::Metadata("a metadata URI must share the client_uri host")),
			| None => return Err(DcrError::Metadata("a metadata URI must be an https URL")),
		}
	}

	let native = body.application_type.as_deref() == Some("native");
	for uri in &body.redirect_uris {
		validate_redirect_uri(uri, native, base)?;
	}

	if body.response_types.as_ref().is_some_and(|types| {
		types
			.iter()
			.any(|ty| ty == "code")
			.ne(&code_grant)
	}) {
		return Err(DcrError::Metadata(
			"response_types must include \"code\" exactly when grant_types includes \
			 \"authorization_code\"",
		));
	}

	let first_grant = code_grant || body.grants(DEVICE_CODE_GRANT);

	if !first_grant || !body.grants("refresh_token") {
		return Err(DcrError::Metadata(
			"grant_types must include \"refresh_token\" and either \"authorization_code\" or \
			 the device grant",
		));
	}

	Ok(())
}

pub(super) fn parse_https(uri: &str) -> Option<Url> {
	let url = Url::parse(uri).ok()?;
	let clean = url.scheme() == "https"
		&& url.host().is_some()
		&& url.username().is_empty()
		&& url.password().is_none();

	clean.then_some(url)
}

fn shares_base(host: &str, base: Option<&str>) -> bool {
	base.is_none_or(|base| {
		host == base
			|| host
				.strip_suffix(base)
				.is_some_and(|prefix| prefix.ends_with('.'))
	})
}

fn validate_redirect_uri(uri: &str, native: bool, base: Option<&str>) -> Result<(), DcrError> {
	let url =
		Url::parse(uri).map_err(|_| DcrError::RedirectUri("redirect_uri is not a valid URI"))?;

	// RFC 6749 §3.1.2 / MSC2966: a redirect URI carries no fragment, in all cases.
	if url.fragment().is_some() {
		return Err(DcrError::RedirectUri("redirect_uri must not contain a fragment"));
	}

	match url.scheme() {
		// MSC2966 host-sharing is a rule for `web` clients. A native client
		// (RFC 8252) may legitimately send an https redirect_uri on a host
		// unrelated to its client_uri (e.g. a universal link), so only the
		// general https shape is enforced here.
		| "https" if native => validate_native_redirect(&url),
		| "https" => validate_web_redirect(&url, base),
		// RFC 8252 §7.3: native loopback http with no registered port.
		| "http" if native && is_loopback(&url) && url.port().is_none() => Ok(()),
		// RFC 8252 §7.1: a private-use scheme is reverse-DNS, without even an empty authority.
		| scheme if native && !url.has_authority() && is_reverse_dns(scheme, base) => Ok(()),
		| _ => Err(DcrError::RedirectUri(
			"redirect_uri scheme is not permitted for this application_type",
		)),
	}
}

fn validate_native_redirect(url: &Url) -> Result<(), DcrError> {
	if !url.username().is_empty() || url.password().is_some() {
		return Err(DcrError::RedirectUri("redirect_uri must not contain userinfo"));
	}

	if url.host_str().is_none() {
		return Err(DcrError::RedirectUri("redirect_uri must have a host"));
	}

	Ok(())
}

fn validate_web_redirect(url: &Url, base: Option<&str>) -> Result<(), DcrError> {
	if !url.username().is_empty() || url.password().is_some() {
		return Err(DcrError::RedirectUri("redirect_uri must not contain userinfo"));
	}

	match url.host_str() {
		| Some(host) if shares_base(host, base) => Ok(()),
		| Some(_) =>
			Err(DcrError::RedirectUri("redirect_uri host must share the client_uri host")),
		| None => Err(DcrError::RedirectUri("redirect_uri must have a host")),
	}
}

fn is_reverse_dns(scheme: &str, base: Option<&str>) -> bool {
	if !scheme.contains('.') {
		return false;
	}

	let Some(host) = base else {
		return true;
	};

	let mut scheme_labels = scheme.split('.');
	host.rsplit('.')
		.all(|label| scheme_labels.next() == Some(label))
}

#[cfg(test)]
mod tests {
	use tuwunel_core::utils::url::redirect_allowlisted;

	use super::*;

	fn request(client_uri: Option<&str>, redirect_uris: &[&str]) -> DcrRequest {
		DcrRequest {
			redirect_uris: owned(redirect_uris),
			client_name: None,
			client_uri: client_uri.map(ToOwned::to_owned),
			logo_uri: None,
			contacts: Vec::new(),
			token_endpoint_auth_method: None,
			grant_types: None,
			response_types: None,
			application_type: None,
			policy_uri: None,
			tos_uri: None,
			software_id: None,
			software_version: None,
		}
	}

	fn owned(items: &[&str]) -> Vec<String> {
		items
			.iter()
			.copied()
			.map(ToOwned::to_owned)
			.collect()
	}

	fn native(mut request: DcrRequest) -> DcrRequest {
		request.application_type = Some("native".to_owned());
		request
	}

	#[test]
	fn web_redirect_rules() {
		let ok = request(Some("https://example.com"), &["https://example.com/cb"]);
		validate_client_metadata(&ok, true).unwrap();

		let subdomain = request(Some("https://example.com"), &["https://app.example.com/cb"]);
		validate_client_metadata(&subdomain, true).unwrap();

		let off_base = request(Some("https://example.com"), &["https://evil.com/cb"]);
		assert!(matches!(
			validate_client_metadata(&off_base, true),
			Err(DcrError::RedirectUri(_))
		));

		let fragment = request(Some("https://example.com"), &["https://example.com/cb#x"]);
		assert!(matches!(
			validate_client_metadata(&fragment, true),
			Err(DcrError::RedirectUri(_))
		));

		let userinfo = request(Some("https://example.com"), &["https://u:p@example.com/cb"]);
		assert!(matches!(
			validate_client_metadata(&userinfo, true),
			Err(DcrError::RedirectUri(_))
		));
	}

	#[test]
	fn client_uri_rules() {
		let missing = request(None, &["https://example.com/cb"]);
		assert!(matches!(validate_client_metadata(&missing, true), Err(DcrError::Metadata(_))));

		let relaxed = request(None, &["https://anywhere.test/cb"]);
		validate_client_metadata(&relaxed, false).unwrap();

		let not_https = request(Some("http://example.com"), &["https://example.com/cb"]);
		assert!(matches!(validate_client_metadata(&not_https, true), Err(DcrError::Metadata(_))));

		let userinfo = request(Some("https://u:p@example.com"), &["https://example.com/cb"]);
		assert!(matches!(validate_client_metadata(&userinfo, true), Err(DcrError::Metadata(_))));

		let empty = request(Some("https://example.com"), &[]);
		assert!(matches!(validate_client_metadata(&empty, true), Err(DcrError::RedirectUri(_))));
	}

	#[test]
	fn native_redirect_rules() {
		let loopback = native(request(Some("https://example.com"), &["http://127.0.0.1/cb"]));
		validate_client_metadata(&loopback, true).unwrap();

		let localhost = native(request(Some("https://example.com"), &["http://localhost/cb"]));
		validate_client_metadata(&localhost, true).unwrap();

		let ipv6 = native(request(Some("https://example.com"), &["http://[::1]/cb"]));
		validate_client_metadata(&ipv6, true).unwrap();

		let ported = native(request(Some("https://example.com"), &["http://127.0.0.1:8080/cb"]));
		assert!(matches!(validate_client_metadata(&ported, true), Err(DcrError::RedirectUri(_))));

		for redirect_uri in ["com.example.app:/cb", "com.example.app:cb", "com.example.app:/"] {
			let private = native(request(Some("https://example.com"), &[redirect_uri]));

			validate_client_metadata(&private, true).unwrap();
		}

		for redirect_uri in ["com.example.app:///cb", "com.example.app://cb"] {
			let authority = native(request(Some("https://example.com"), &[redirect_uri]));

			assert!(matches!(
				validate_client_metadata(&authority, true),
				Err(DcrError::RedirectUri(_))
			));
		}

		for (client_uri, redirect_uri) in [
			("https://javascript", "javascript:alert(1)"),
			("https://data", "data:text/html,dangerous"),
			("https://vbscript", "vbscript:msgbox(1)"),
			("https://myapp", "myapp:/cb"),
		] {
			let dotless = native(request(Some(client_uri), &[redirect_uri]));

			assert!(matches!(
				validate_client_metadata(&dotless, true),
				Err(DcrError::RedirectUri(_))
			));
		}

		let bad_private = native(request(Some("https://example.com"), &["com.evil.app:/cb"]));
		assert!(matches!(
			validate_client_metadata(&bad_private, true),
			Err(DcrError::RedirectUri(_))
		));

		let claimed = native(request(Some("https://example.com"), &["https://example.com/cb"]));
		validate_client_metadata(&claimed, true).unwrap();

		// Issue #638: a native client may register an https redirect_uri on a
		// host that differs from its client_uri; host-sharing is a web rule.
		let foreign_https =
			native(request(Some("https://fluffychat.im"), &["https://fluffy.example.org/"]));
		validate_client_metadata(&foreign_https, true).unwrap();

		// A web client is still held to the host-sharing requirement.
		let web_foreign = request(Some("https://fluffychat.im"), &["https://fluffy.example.org/"]);
		assert!(matches!(
			validate_client_metadata(&web_foreign, true),
			Err(DcrError::RedirectUri(_))
		));

		let web_http = request(Some("https://example.com"), &["http://127.0.0.1/cb"]);
		assert!(matches!(
			validate_client_metadata(&web_http, true),
			Err(DcrError::RedirectUri(_))
		));
	}

	#[test]
	fn grant_and_response_rules() {
		let mut bad_response = request(Some("https://example.com"), &["https://example.com/cb"]);
		bad_response.response_types = Some(vec!["token".to_owned()]);
		assert!(matches!(
			validate_client_metadata(&bad_response, true),
			Err(DcrError::Metadata(_))
		));

		let mut ok_response = request(Some("https://example.com"), &["https://example.com/cb"]);
		ok_response.response_types = Some(vec!["code".to_owned(), "token".to_owned()]);
		validate_client_metadata(&ok_response, true).unwrap();

		let mut bad_grant = request(Some("https://example.com"), &["https://example.com/cb"]);
		bad_grant.grant_types = Some(vec!["authorization_code".to_owned()]);
		assert!(matches!(validate_client_metadata(&bad_grant, true), Err(DcrError::Metadata(_))));

		let mut ok_grant = request(Some("https://example.com"), &["https://example.com/cb"]);
		ok_grant.grant_types = Some(vec![
			"authorization_code".to_owned(),
			"refresh_token".to_owned(),
			"urn:custom".to_owned(),
		]);
		validate_client_metadata(&ok_grant, true).unwrap();
	}

	#[test]
	fn device_grant_rules() {
		let device = |redirect_uris: &[&str], grant_types: &[&str]| DcrRequest {
			grant_types: Some(owned(grant_types)),
			..request(Some("https://example.com"), redirect_uris)
		};

		let redirectless = device(&[], &[DEVICE_CODE_GRANT, "refresh_token"]);

		validate_client_metadata(&redirectless, true).unwrap();

		let off_base = device(&["https://evil.com/cb"], &[DEVICE_CODE_GRANT, "refresh_token"]);

		assert!(matches!(
			validate_client_metadata(&off_base, true),
			Err(DcrError::RedirectUri(_))
		));

		let code_response = DcrRequest {
			response_types: Some(vec!["code".to_owned()]),
			..device(&[], &[DEVICE_CODE_GRANT, "refresh_token"])
		};

		assert!(matches!(
			validate_client_metadata(&code_response, true),
			Err(DcrError::Metadata(_))
		));

		for grant_types in [[DEVICE_CODE_GRANT], ["refresh_token"]] {
			let incomplete = device(&[], &grant_types);

			assert!(matches!(
				validate_client_metadata(&incomplete, true),
				Err(DcrError::Metadata(_))
			));
		}

		let with_code = device(&[], &["authorization_code", "refresh_token", DEVICE_CODE_GRANT]);

		assert!(matches!(
			validate_client_metadata(&with_code, true),
			Err(DcrError::RedirectUri(_))
		));
	}

	#[test]
	fn metadata_uri_common_base() {
		let mut off_base = request(Some("https://example.com"), &["https://example.com/cb"]);
		off_base.logo_uri = Some("https://cdn.evil.com/logo.png".to_owned());
		assert!(matches!(validate_client_metadata(&off_base, true), Err(DcrError::Metadata(_))));

		let mut on_base = request(Some("https://example.com"), &["https://example.com/cb"]);
		on_base.logo_uri = Some("https://cdn.example.com/logo.png".to_owned());
		validate_client_metadata(&on_base, true).unwrap();
	}

	#[test]
	fn fragment_rejected_in_all_cases() {
		let loopback = native(request(Some("https://example.com"), &["http://127.0.0.1/cb#x"]));
		assert!(matches!(
			validate_client_metadata(&loopback, true),
			Err(DcrError::RedirectUri(_))
		));

		let private = native(request(Some("https://example.com"), &["com.example.app:/cb#x"]));
		assert!(matches!(
			validate_client_metadata(&private, true),
			Err(DcrError::RedirectUri(_))
		));
	}

	#[test]
	fn allowlist_covers_hosts_and_private_use_schemes() {
		let allowed = ["element.io".to_owned(), "io.element.android:".to_owned()];

		assert!(redirect_allowlisted(&allowed, "https://element.io/oauth/ios/x"));
		// A private-use scheme has no host, so the scheme stands in for one.
		assert!(redirect_allowlisted(&allowed, "io.element.android:/callback"));
		assert!(redirect_allowlisted(&["Element.IO".to_owned()], "https://element.io/cb"));

		assert!(!redirect_allowlisted(&allowed, "http://element.io/cb"));
		assert!(!redirect_allowlisted(&allowed, "attacker://element.io/cb"));
		assert!(redirect_allowlisted(&allowed, "io.element.android://callback"));
		assert!(!redirect_allowlisted(&allowed, "https://io.element.android/cb"));

		assert!(!redirect_allowlisted(&allowed, "https://attacker.example/callback"));
		assert!(!redirect_allowlisted(&allowed, "com.attacker.app:/callback"));
		assert!(!redirect_allowlisted(&allowed, "https://app.element.io/cb"));
		assert!(!redirect_allowlisted(&[], "https://element.io/cb"));
		assert!(!redirect_allowlisted(&allowed, "not a uri"));
	}

	#[test]
	fn error_envelope_is_bad_request() {
		assert_eq!(DcrError::Metadata("x").into_response().status(), StatusCode::BAD_REQUEST);
		assert_eq!(
			DcrError::RedirectUri("x")
				.into_response()
				.status(),
			StatusCode::BAD_REQUEST
		);
	}
}
