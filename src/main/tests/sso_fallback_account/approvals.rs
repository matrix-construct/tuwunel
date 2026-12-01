use reqwest::{Client, Response, StatusCode, header::LOCATION};
use serde_json::Value;
use tuwunel_core::{
	Err, Result,
	result::NotFound,
	ruma::{OwnedUserId, UserId},
};
use tuwunel_service::{Services, oauth::unique_id_sub};

use super::{
	CALLBACK, IDP, SignIn, TRUSTED,
	admin::{accepted, refused},
	sign_in, sign_in_to,
	sso::{CLIENT, signed_in},
};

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

/// An approval on an address links only a sign-in whose provider vouches for it.
///
/// Mallory presents Ruth's approved address unverified, then with no flag, at
/// the untrusted provider: both sign-ins are refused, link nothing and keep the
/// approval, which Ruth's verified sign-in then spends. An approval on a claim
/// that is no string is refused, and a forced one keeps Ruth's link. At the
/// trusted provider Sybil's unverified address is refused alike, and Sara's
/// unflagged one spends her approval under a username that would otherwise
/// name a new account.
pub(super) async fn vouched_addresses(
	services: &Services,
	base: &str,
	client: &Client,
) -> Result {
	let ruth = local_account(services, "ruth").await?;
	let sara = local_account(services, "sara").await?;
	let associate = |idp: &str, user_id: &UserId| {
		let mailbox = user_id.localpart();

		format!("query oauth associate {idp} {user_id} --claim email={mailbox}@Example.ORG")
	};

	let pending = |user_id: &UserId| {
		services
			.oauth
			.sessions
			.is_user_association_pending(user_id)
	};

	accepted(services, &associate(IDP, &ruth)).await?;
	accepted(services, &associate(TRUSTED, &sara)).await?;

	let mallory = SignIn {
		idp: IDP,
		callback: CALLBACK,
		destination: CLIENT,
		sub: "mallory",
		username: "mallory",
		mailbox: "ruth.unverified",
	};

	assert_forbidden(services, sign_in_to(client, base, mallory).await?).await?;

	let unflagged = SignIn { mailbox: "ruth.unflagged", ..mallory };

	assert_forbidden(services, sign_in_to(client, base, unflagged).await?).await?;

	let provider = services.oauth.providers.get(IDP).await?;
	let mallory_identity = unique_id_sub((&provider, "mallory"))?;
	let linked = services
		.oauth
		.sessions
		.get_by_unique_id(&mallory_identity)
		.await;

	let kept = pending(&ruth);
	let response = sign_in(client, base, CALLBACK, "ruth", "ruth").await?;
	let owner = signed_in(services, &response).await?;
	let spent = !pending(&ruth);

	assert!(linked.is_not_found(), "mallory's identity is linked to no account");
	assert!(kept, "the refused sign-ins spend no approval");
	assert_eq!(owner, ruth, "ruth's verified address links her");
	assert!(spent, "ruth's sign-in spends her approval");

	for claim in ["email_verified=true", "login=ruth"] {
		let associate = format!("query oauth associate {IDP} {ruth} --claim {claim} --force");

		refused(services, &associate, "accepted claims").await?;
	}

	let ruth_identity = unique_id_sub((&provider, "ruth"))?;
	let kept = services
		.oauth
		.sessions
		.get_by_unique_id(&ruth_identity)
		.await;

	assert!(kept.is_ok(), "the refused commands keep ruth's link");
	assert!(!pending(&ruth), "the refused commands add no approval");

	let sybil = SignIn {
		idp: TRUSTED,
		sub: "sybil",
		username: "sybil",
		mailbox: "sara.unverified",
		..mallory
	};

	assert_forbidden(services, sign_in_to(client, base, sybil).await?).await?;

	let kept = pending(&sara);
	let vouched = SignIn {
		sub: "sara",
		username: "sarah",
		mailbox: "sara.unflagged",
		..sybil
	};

	let response = sign_in_to(client, base, vouched).await?;
	let owner = signed_in(services, &response).await?;

	assert!(kept, "the trusted refusal spends no approval");
	assert_eq!(owner, sara, "the trusted provider vouches for an unflagged address");
	assert!(!pending(&sara), "sara's sign-in spends her approval");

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

async fn assert_forbidden(services: &Services, response: Response) -> Result {
	if response.status() != StatusCode::FORBIDDEN {
		let account = signed_in(services, &response).await?;

		return Err!("the sign-in was not refused; it signed in as {account}");
	}

	let redirected = response.headers().contains_key(LOCATION);
	let error: Value = response.json().await?;

	assert!(!redirected, "a refused sign-in carries no login token");
	assert_eq!(error["errcode"], "M_FORBIDDEN");

	Ok(())
}
