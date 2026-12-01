use reqwest::{Client, StatusCode};
use serde_json::Value;
use tuwunel_core::{
	Result,
	ruma::{OwnedUserId, UserId},
};
use tuwunel_service::Services;

use super::{CALLBACK, IDP, admin::accepted, sign_in, sso::signed_in};

/// An approval links one identity, once, and an ambiguous one links none.
///
/// Harriet's approval on her username links her first sign-in, so a later
/// identity claiming the same username gets an account of its own. Lena's
/// approval for that username stays hers: Harriet's next sign-in follows her
/// link and spends none of it, and unlinking Lena withdraws it. Approvals for
/// Lena and Mona on one username refuse the sign-in presenting it, which spends
/// neither, until Mona's is withdrawn and the next one reaches Lena.
pub(super) async fn associations(services: &Services, base: &str, client: &Client) -> Result {
	let harriet = local_account(services, "harriet").await?;
	let lena = local_account(services, "lena").await?;
	let mona = local_account(services, "mona").await?;

	let associate = |user_id: &UserId, username: &str| {
		format!("query oauth associate {IDP} {user_id} --claim preferred_username={username}")
	};

	let unlink = |user_id: &UserId| format!("query oauth delete {user_id} --force");

	let pending = |user_id: &UserId| {
		services
			.oauth
			.sessions
			.is_user_association_pending(user_id)
	};

	accepted(services, &associate(&harriet, "hattie")).await?;

	let response = sign_in(client, base, CALLBACK, "harriet", "hattie").await?;
	let linked = signed_in(services, &response).await?;

	accepted(services, &associate(&lena, "hattie")).await?;

	let response = sign_in(client, base, CALLBACK, "harriet", "hattie").await?;
	let relinked = signed_in(services, &response).await?;
	let shadowed = pending(&lena);

	accepted(services, &unlink(&lena)).await?;

	let withdrawn = !pending(&lena);
	let response = sign_in(client, base, CALLBACK, "hattie", "hattie").await?;
	let later = signed_in(services, &response).await?;

	assert_eq!(linked, harriet, "the approval links harriet's identity");
	assert_eq!(relinked, harriet, "her link decides her next sign-in");
	assert!(shadowed, "a sign-in its link decides spends no approval");
	assert!(withdrawn, "unlinking lena withdraws her approval");
	assert_eq!(later.localpart(), "hattie", "a later identity gets its own account");

	accepted(services, &associate(&lena, "twin")).await?;
	accepted(services, &associate(&mona, "twin")).await?;

	let refused = sign_in(client, base, CALLBACK, "twin", "twin").await?;
	let status = refused.status();
	let error: Value = refused.json().await?;
	let kept = pending(&lena) && pending(&mona);

	accepted(services, &unlink(&mona)).await?;

	let response = sign_in(client, base, CALLBACK, "twin", "twin").await?;
	let resolved = signed_in(services, &response).await?;

	assert_eq!(status, StatusCode::FORBIDDEN);
	assert_eq!(error["errcode"], "M_FORBIDDEN");
	assert!(kept, "the refused sign-in spends neither approval");
	assert_eq!(resolved, lena, "with mona's withdrawn, lena's approval links");

	Ok(())
}

async fn local_account(services: &Services, localpart: &str) -> Result<OwnedUserId> {
	let user_id = UserId::parse_with_server_name(localpart, services.globals.server_name())?;

	services
		.users
		.create(&user_id, Some("test-password"), None)
		.await?;

	Ok(user_id)
}
