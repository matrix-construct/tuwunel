use serde_json::{Value, json};
use tuwunel_core::Result;
use tuwunel_database::Cbor;
use tuwunel_service::{
	oauth::server::{ClientRegistration, DEVICE_CODE_GRANT},
	users::LoginTokenPurpose,
};

use super::{API, REDIRECT, Site};

const TERMS: &str = "https://app.example/terms?a={token}&b='";
const POLICY: &str = "https://app.example/privacy";

/// Both approval pages link to the terms and the privacy policy an application
/// registered.
///
/// Older registrations may hold addresses that are not `https`. Neither page
/// shows them.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn links(site: &Site<'_>) -> Result {
	let none = site.register(metadata(None, None)).await?;
	let both = site
		.register(metadata(Some(TERMS), Some(POLICY)))
		.await?;

	let privacy = site
		.register(metadata(None, Some(POLICY)))
		.await?;

	let oidc = site.services.oauth.get_server()?;
	let registered = oidc.get_client(&none).await?;
	let old = ClientRegistration {
		client_id: "registered-long-ago".to_owned(),
		tos_uri: Some("javascript:alert(1)".to_owned()),
		policy_uri: Some("http://app.example/privacy".to_owned()),
		..registered
	};

	site.services.db["oidcclientid_registration"].raw_put(&old.client_id, Cbor(&old));

	for (client_id, terms, policy) in [
		(&none, false, false),
		(&both, true, true),
		(&privacy, false, true),
		(&old.client_id, false, false),
	] {
		for page in [approval_page(site, client_id).await?, device_page(site, client_id).await?] {
			assert_eq!(page.contains(">Terms of service</a>"), terms, "{client_id}: {page}");
			assert_eq!(page.contains(">Privacy policy</a>"), policy, "{client_id}: {page}");
			assert_eq!(page.contains("class=\"auth-nav\""), terms || policy, "{client_id}");
			assert!(!page.contains("javascript:"), "{client_id}");
			assert!(!page.contains("http://app.example"), "{client_id}");
			assert_eq!(page.contains("a=&#123;token&#125;&amp;b="), terms, "{client_id}: {page}");
		}
	}

	Ok(())
}

fn metadata(terms: Option<&str>, policy: Option<&str>) -> Value {
	json!({
		"redirect_uris": [REDIRECT],
		"grant_types": ["authorization_code", DEVICE_CODE_GRANT, "refresh_token"],
		"tos_uri": terms,
		"policy_uri": policy,
	})
}

#[tracing::instrument(level = "debug", skip_all)]
async fn approval_page(site: &Site<'_>, client_id: &str) -> Result<String> {
	let (req_id, token) = site.pending(client_id, "query").await?;
	let query = [("oidc_req_id", req_id.as_str()), ("loginToken", &token)];

	text(site, "_complete", &query).await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn device_page(site: &Site<'_>, client_id: &str) -> Result<String> {
	let grant = site
		.services
		.oauth
		.get_server()?
		.create_device_grant(client_id, API);

	let token = site.login_token(LoginTokenPurpose::Device);
	let query = [("user_code", grant.user_code.as_str()), ("loginToken", &token)];

	text(site, "device_callback", &query).await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn text(site: &Site<'_>, page: &str, query: &[(&str, &str)]) -> Result<String> {
	let page = site.get(page, query).await?.text().await?;

	assert!(page.contains("value=\"approve\""), "not an approval page: {page}");

	Ok(page)
}
