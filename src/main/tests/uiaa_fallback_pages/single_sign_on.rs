use reqwest::{StatusCode, header::LOCATION};
use serde_json::{json, value::to_raw_value};
use tuwunel_core::{
	Result,
	ruma::{
		DeviceId, UserId,
		api::client::uiaa::{AuthFlow, AuthType, UiaaInfo},
	},
};

use super::{Browser, DONE, NO_PAGE, UNAVAILABLE, assert_page};

const SSO: &str = "m.login.sso";
const OAUTH: &str = "m.oauth";
const RESET: &str =
	"https://localhost/_tuwunel/oidc/account?action=org.matrix.cross_signing_reset";

/// Single sign-on and the OAuth approval have pages that lead elsewhere: to the
/// provider, and to the account page.
///
/// A session that cannot be completed by single sign-on gets no button for it.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn single_sign_on_pages(browser: &Browser<'_>) -> Result {
	let password = browser.deactivation("pagessso").await?;
	let user = browser.user("pagessso")?;

	for session in ["no-such-session", &password] {
		let page = browser.get("v3", SSO, session).await?;

		assert_page(page, StatusCode::NOT_FOUND, UNAVAILABLE).await?;
	}

	let session = "single-sign-on-page-session";

	store(browser, &user, session, &[]);

	let page = browser.get("v3", SSO, session).await?;
	let link = format!("sso/redirect/test-idp?redirectUrl=uiaa:{session}\"");

	assert_page(page, StatusCode::OK, &link).await?;
	store(browser, &user, session, &[AuthType::Sso]);
	assert_page(browser.get("r0", SSO, session).await?, StatusCode::OK, DONE).await?;

	let page = browser.get("v3", OAUTH, session).await?;

	assert_eq!(page.status(), StatusCode::FOUND);
	assert_eq!(page.headers()[LOCATION], RESET);

	for stage in [SSO, OAUTH] {
		let page = browser.post("v3", stage, session, &[]).await?;

		assert_page(page, StatusCode::NOT_FOUND, NO_PAGE).await?;
	}

	Ok(())
}

fn store(browser: &Browser<'_>, user: &UserId, session: &str, completed: &[AuthType]) {
	let device: &DeviceId = "PAGESDEVICE".into();
	let params = json!({"m.login.sso": {"identity_providers": [{"id": "test-idp"}]}});
	let info = UiaaInfo {
		flows: vec![AuthFlow::new(vec![AuthType::Sso])],
		completed: completed.to_vec(),
		params: to_raw_value(&params).ok(),
		session: Some(session.to_owned()),
		..Default::default()
	};

	browser
		.services
		.uiaa
		.update_uiaa_session(user, device, session, Some(&info));
}
