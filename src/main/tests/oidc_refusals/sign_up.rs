use serde_json::Value;
use tuwunel_core::{Config, Result};
use tuwunel_service::registration_tokens::TokenExpires;

use super::{Site, config::amend};

/// Sign-up is offered only while the built-in page can finish it, which an
/// email requirement rules out.
///
/// A requirement on registering with a token counts only while a token exists.
/// Nothing listens at the mail server's address, and nothing is sent there.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn sign_up(site: &Site<'_>) -> Result {
	assert_offered(site, "no email", true).await?;

	let original = amend(site.services, |mut config: Config| {
		config.smtp.require_email_for_registration = true;
		config
	})?;

	assert_offered(site, "email", false).await?;
	amend(site.services, |mut config: Config| {
		config.smtp.require_email_for_registration = false;
		config.smtp.require_email_for_token_registration = true;
		config
	})?;

	assert_offered(site, "email with a token, none made", true).await?;

	let tokens = &site.services.registration_tokens;
	let expires = TokenExpires { max_uses: None, max_age: None };
	let (token, _) = tokens.create_token(None, None, expires).await?;

	assert_offered(site, "email with a token", false).await?;
	tokens.revoke_token(&token).await?;
	site.services
		.config
		.replace(Config::clone(&original))?;

	Ok(())
}

/// The metadata, the login page's link and the page for `prompt=create` agree.
///
/// A request for sign-up that cannot be served still gets the login form.
#[tracing::instrument(level = "debug", skip_all)]
async fn assert_offered(site: &Site<'_>, name: &str, offered: bool) -> Result {
	let advertised = advertises_create(site).await?;
	let client_id = site.register_app().await?;
	let (req_id, _) = site.pending(&client_id, "query").await?;
	let query = [("oidc_req_id", req_id.as_str())];
	let login = page(site, &query).await?;
	let create = page(site, &[query[0], ("view", "register")]).await?;

	assert_eq!(advertised, offered, "{name}: metadata");
	assert_eq!(login.contains("view=register"), offered, "{name}: login page");
	assert!(create.contains("name=\"username\""), "{name}: a page with a form");
	assert_eq!(create.contains("Create account</h1>"), offered, "{name}: prompt=create");

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn advertises_create(site: &Site<'_>) -> Result<bool> {
	let metadata: Value = site
		.client
		.get(format!("{}/_matrix/client/v1/auth_metadata", site.base))
		.send()
		.await?
		.json()
		.await?;

	let create = metadata["prompt_values_supported"]
		.as_array()
		.is_some_and(|prompts| prompts.iter().any(|prompt| prompt == "create"));

	Ok(create)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn page(site: &Site<'_>, query: &[(&str, &str)]) -> Result<String> {
	site.get("native", query)
		.await?
		.text()
		.await
		.map_err(Into::into)
}
