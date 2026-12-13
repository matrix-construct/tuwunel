use reqwest::StatusCode;
use serde_json::json;
use tuwunel_core::{
	Result,
	config::IdentityProvider,
	itertools::Itertools,
	ruma::{UserId, api::client::uiaa::UiaaInfo},
};

use super::{
	CLIENT, Grant, SYNC, Site, authorize, callback, expect_eq, expect_member,
	expect_member_events, expect_name, expect_new_avatar, joined_room, media_count, profile,
	registered, signed_in, sso::grant,
};

const ACCEPTED: bool = true;
const REJECTED: bool = false;

pub(super) async fn uiaa_refresh_requires_owner(site: Site<'_>) -> Result {
	let token = "sso-profile-sync-owner-access-token";
	let other_token = "sso-profile-sync-other-access-token";
	let sub = "owner";
	let owner = registered(site, SYNC, sub, Some(b"first")).await?;
	let other = registered(site, SYNC, "other", None).await?;

	joined_room(site, &other, other_token).await?;

	let url = format!("{}/_matrix/client/v3/account/deactivate", site.base);
	let attempt = async |owned: bool| {
		let response = site
			.client
			.post(url.as_str())
			.bearer_auth(if owned { token } else { other_token })
			.json(&json!({}))
			.send()
			.await?;

		assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

		let challenge: UiaaInfo = response.json().await?;
		let destination = format!("uiaa:{}", challenge.session.expect("UIAA session"));
		let grant = authorize(site.client, site.base, SYNC, &destination).await?;
		let response = callback(site, SYNC, sub, &grant).await?;
		let expected = if owned {
			StatusCode::FOUND
		} else {
			StatusCode::FORBIDDEN
		};

		expect_eq("UIAA callback", response.status(), expected)
	};

	check_refresh(site, &owner, token, sub, attempt).await
}

pub(super) async fn chain_waits_for_last_provider(site: Site<'_>) -> Result {
	let (first, last) = site
		.services
		.config
		.identity_provider
		.values()
		.filter(|idp| idp.default)
		.map(IdentityProvider::id)
		.collect_tuple()
		.expect("two default providers");

	let sub = "chain";
	let picture = site.stand_in.serve(sub, b"first");

	site.stand_in.claim(sub, Some(sub), Some(picture));

	let chain = async |valid: bool| {
		let initial = authorize(site.client, site.base, first, CLIENT).await?;
		let redirect = callback(site, first, sub, &initial).await?;
		let next = grant(&redirect)?;
		let next = if valid {
			next
		} else {
			Grant { cookie: initial.cookie, ..next }
		};

		callback(site, last, "final", &next).await
	};

	let response = chain(ACCEPTED).await?;
	let user = signed_in(site.services, &response).await?;
	let attempt = async |valid: bool| {
		let response = chain(valid).await?;

		if !valid {
			return expect_eq("cookie", response.status(), StatusCode::UNAUTHORIZED);
		}

		let account = signed_in(site.services, &response).await?;

		expect_eq("account", &account, &user)
	};

	check_refresh(site, &user, "sso-profile-sync-chain-access-token", sub, attempt).await
}

async fn check_refresh(
	site: Site<'_>,
	user: &UserId,
	token: &str,
	sub: &str,
	attempt: impl AsyncFn(bool) -> Result,
) -> Result {
	let (room, joined) = joined_room(site, user, token).await?;
	let before = profile(site, user).await;
	let media = media_count(site, user).await?;
	let picture = site.stand_in.serve(sub, b"second");

	site.stand_in
		.claim(sub, Some("changed"), Some(picture));

	attempt(REJECTED).await?;
	expect_eq("profile", &profile(site, user).await, &before)?;
	expect_eq("media", media_count(site, user).await?, media)?;
	expect_member_events(site, token, &room, joined).await?;

	attempt(ACCEPTED).await?;
	expect_name(site, user, "changed \u{1f495}").await?;
	expect_new_avatar(site, user, before.1.as_deref(), b"second").await?;
	expect_member_events(site, token, &room, joined.saturating_add(1)).await?;
	expect_member(site, token, &room, user).await
}
