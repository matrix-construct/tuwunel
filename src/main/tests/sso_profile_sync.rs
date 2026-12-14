#![cfg(test)]

#[expect(
	dead_code,
	reason = "Only an assertion that a command is accepted serves these tests."
)]
mod admin;

#[expect(
	dead_code,
	reason = "Only readiness, room creation and GETs are shared with the client API harness."
)]
mod client;
mod fixture;

#[expect(
	dead_code,
	reason = "Minting by user serves the JWT login tests."
)]
mod jwt;

#[expect(
	dead_code,
	reason = "Checking that an account exists serves the other SSO tests."
)]
mod sso;

#[path = "fixture/expect.rs"]
mod expect;
#[path = "sso_profile_sync/flows/mod.rs"]
mod flows;
#[path = "client/get.rs"]
mod get;
#[path = "client/member_events.rs"]
mod member_events;
#[path = "client/query.rs"]
mod query;
#[path = "sso_profile_sync/stand_in/mod.rs"]
mod stand_in;

use std::{net::TcpListener, pin::pin, sync::Arc, time::Duration};

use futures::future::{join, select};
use reqwest::{Client, Response, redirect::Policy};
use serde_json::json;
use tuwunel_core::{
	Result, err,
	itertools::Itertools,
	ruma::{
		Mxc, MxcUri, OwnedMxcUri, OwnedRoomId, OwnedUserId, RoomId, UserId,
		exports::serde::Serialize,
	},
	utils::BoolExt,
};
use tuwunel_database::Cbor;
use tuwunel_service::{
	Services,
	oauth::{Session, UserInfo, unique_id_sub},
	users::{NewDevice, Register},
};

use self::{
	admin::accepted,
	client::Client as Harness,
	expect::expect_eq,
	fixture::boot,
	flows::{chain_waits_for_last_provider, uiaa_refresh_requires_owner},
	sso::{CLIENT, Grant, authorize, complete, flag, option, provider, signed_in},
	stand_in::{Claims, StandIn, serve_provider},
};

type AvatarBytes = Option<Vec<u8>>;
type Profile = (Option<String>, Option<OwnedMxcUri>);

#[derive(Clone, Copy)]
struct Site<'a> {
	services: &'a Services,
	base: &'a str,
	client: &'a Client,
	stand_in: &'a StandIn,
}

/// A session as the previous release stored it, holding what a sign-in reads.
///
/// That release recorded none of the values an account last agreed with its
/// provider on, so neither field is here. A sign-in stored the provider's
/// access token, and an adoption stored none.
#[derive(Serialize)]
#[serde(crate = "tuwunel_core::ruma::exports::serde")]
struct StoredSession<'a> {
	idp_id: Option<&'a str>,
	sess_id: Option<&'a str>,
	access_token: Option<&'a str>,
	user_id: Option<&'a UserId>,
	user_info: Option<&'a UserInfo>,
}

const SYNC: &str = "sync-idp";
const ALWAYS: &str = "always-idp";
const NEVER: &str = "never-idp";
const NAMES: &str = "names-idp";
const LINKED: &str = "linked-idp";
const CALLBACK: &str = "_tuwunel/sso/callback";
const NO_DENYLIST: &str = "network.http.ip_range_denylist=[]";

/// A returning sign-in refreshes the display name and avatar from the provider.
///
/// By default a field follows the provider while it still holds what it last
/// agreed on with the provider. So a user's own name, a removed avatar, the
/// profile of an account an admin linked and a second provider's other name
/// all stay, and a missing claim changes nothing.
///
/// "always" overwrites even an admin's edit, "never" refreshes nothing and
/// fetches no picture, and each field takes its own key. The display name
/// lock does not stop the refresh, and neither does the provider being
/// untrusted.
///
/// A locked sign-in records nothing. A session stored before the refresh
/// existed starts from its last claims. A picture imports from the provider's
/// own origin, at registration too, and is refused from a denylisted one. A
/// redirect is followed on the provider's origin and screened once it leaves:
/// refused at a denylisted address, and imported by a second server whose
/// denylist is empty.
///
/// A name and a picture changed together reach a room as one member event. The
/// same picture written again reuses the media last imported while its bytes
/// still match.
#[test]
fn sso_profile_sync() -> Result {
	let denylisted = booted("sso-profile-sync", None, exercise);
	let unlisted = booted("sso-profile-sync-unlisted", Some(NO_DENYLIST), exercise_unlisted);

	failures([("default denylist", denylisted), ("empty denylist", unlisted)])
}

/// Boot a server with the stand-in provider and its configurations, plus
/// `extra`, and run `exercise` against it.
///
/// Each boot gets its own database name and its own stand-in listeners, so
/// boots run one after another in one process.
#[tracing::instrument(level = "debug", skip(exercise))]
fn booted<Exercise>(name: &str, extra: Option<&str>, exercise: Exercise) -> Result
where
	Exercise: for<'a> AsyncFnOnce(Site<'a>) -> Result,
{
	let (listener, issuer) = loopback()?;
	let (elsewhere, elsewhere_origin) = loopback()?;
	let stand_in = StandIn::new(issuer, elsewhere_origin);
	let options: Vec<_> = [SYNC, ALWAYS, NEVER, NAMES, LINKED, "chain-a", "chain-b"]
		.into_iter()
		.flat_map(|idp| provider(idp, idp, &stand_in.issuer))
		.chain([
			flag("chain-a", "default", true),
			flag("chain-b", "default", true),
			option(ALWAYS, "update_displayname", "always"),
			option(ALWAYS, "update_avatar", "always"),
			option(NEVER, "update_displayname", "never"),
			option(NEVER, "update_avatar", "never"),
			option(NAMES, "update_avatar", "never"),
			flag(LINKED, "trusted", true),
			format!("identity_provider.{LINKED}.userid_claims=[\"preferred_username\"]"),
			"profile.enable_set_displayname=false".to_owned(),
			"logging.enable=false".to_owned(),
			"authentication.oidc.registration_allowed_redirect_hosts=[\"client.example\"]"
				.to_owned(),
		])
		.chain(extra.map(ToOwned::to_owned))
		.collect();

	let options = options.iter().map(String::as_str);

	boot(name, options, async move |services, base| {
		let client = Client::builder()
			.redirect(Policy::none())
			.timeout(Duration::from_secs(10))
			.build()?;

		let stand_in = Arc::new(stand_in);
		let site = Site {
			services,
			base,
			client: &client,
			stand_in: &stand_in,
		};

		let serve = serve_provider(listener, elsewhere, Arc::clone(&stand_in));
		let exercise = exercise(site);

		select(pin!(serve), pin!(exercise))
			.await
			.factor_first()
			.0
	})
}

#[tracing::instrument(level = "debug")]
fn loopback() -> Result<(TcpListener, String)> {
	let listener = TcpListener::bind(("127.0.0.1", 0))?;
	let origin = format!("http://{}", listener.local_addr()?);

	listener.set_nonblocking(true)?;

	Ok((listener, origin))
}

/// Run every case, then fail naming each case that failed.
///
/// Each case signs in as its own subjects, so a failing case leaves the others
/// to run and report.
#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(site: Site<'_>) -> Result {
	failures([
		("registration import", imported(site).await),
		("name followed", name_followed(site).await),
		("own name kept", own_name_kept(site).await),
		("missing claims", missing_claims(site).await),
		("same picture", same_picture(site).await),
		("changed picture", changed_picture(site).await),
		("avatar filled", avatar_filled(site).await),
		("removal kept", removal_kept(site).await),
		("always overwrites", always_overwrites(site).await),
		("lock ignored", lock_ignored(site).await),
		("locked sign-in", locked_sign_in(site).await),
		("suspended sign-in", suspended_sign_in(site).await),
		("linked account", linked_account(site).await),
		("adopted account", adopted_account(site).await),
		("stored session", stored_session(site).await),
		("second provider", second_provider(site).await),
		("denylisted origin", denylisted(site).await),
		("stored session filled", stored_session_filled(site).await),
		("never", never(site).await),
		("names only", names_only(site).await),
		("empty picture", empty_picture(site).await),
		("redirect on origin", redirect_on_origin(site).await),
		("redirect off origin", redirect_off_origin(site).await),
		("both changed", both_changed(site).await),
		("picture reused", picture_reused(site).await),
		("UIAA owner", uiaa_refresh_requires_owner(site).await),
		("last provider", chain_waits_for_last_provider(site).await),
	])
}

/// The cases needing an origin off the provider's that the screen admits.
///
/// They run on a second server, whose denylist is empty, so a loopback origin
/// stands in for a public one.
#[tracing::instrument(level = "debug", skip_all)]
async fn exercise_unlisted(site: Site<'_>) -> Result {
	failures([
		("redirect admitted", redirect_admitted(site).await),
		("redirect unresolvable", redirect_unresolvable(site).await),
	])
}

fn failures(verdicts: impl IntoIterator<Item = (&'static str, Result)>) -> Result {
	let failed = verdicts
		.into_iter()
		.filter_map(|(case, verdict)| {
			verdict
				.err()
				.map(|error| format!("{case}: {error}"))
		})
		.join("; ");

	BoolExt::ok_or_else(failed.is_empty(), || err!("{failed}"))
}

async fn imported(site: Site<'_>) -> Result {
	let user_id = registered(site, SYNC, "ivy", Some(b"ivy-1")).await?;

	expect_avatar_bytes(site, &user_id, b"ivy-1").await
}

async fn name_followed(site: Site<'_>) -> Result {
	let token = "sso-profile-sync-ann-access-token";
	let (user_id, room_id, joined) = registered_in_room(site, "ann", token).await?;

	site.stand_in.claim("ann", Some("ann lee"), None);
	account(site, SYNC, "ann").await?;
	expect_name(site, &user_id, "ann lee 💕").await?;

	let joined = joined.saturating_add(1);

	expect_member_events(site, token, &room_id, joined).await
}

/// Register `sub` by its first sign-in and create a room it alone joins.
///
/// Returns the account, the room and how many member events the room holds.
#[tracing::instrument(level = "debug", skip_all)]
async fn registered_in_room(
	site: Site<'_>,
	sub: &str,
	token: &str,
) -> Result<(OwnedUserId, OwnedRoomId, usize)> {
	let user_id = registered(site, SYNC, sub, None).await?;
	let (room_id, joined) = joined_room(site, &user_id, token).await?;

	Ok((user_id, room_id, joined))
}

async fn own_name_kept(site: Site<'_>) -> Result {
	let user_id = registered(site, SYNC, "dee", None).await?;

	site.services
		.profile
		.set_displayname(&user_id, Some("dee's own"), None)
		.await?;

	site.stand_in.claim("dee", Some("dee two"), None);
	account(site, SYNC, "dee").await?;

	expect_name(site, &user_id, "dee's own").await
}

async fn missing_claims(site: Site<'_>) -> Result {
	let user_id = registered(site, SYNC, "bo", Some(b"bo-1")).await?;
	let before = profile(site, &user_id).await;

	BoolExt::ok_or_else(before.1.is_some(), || err!("no avatar imported"))?;

	site.stand_in.claim("bo", None, None);
	account(site, SYNC, "bo").await?;

	expect_eq("profile", profile(site, &user_id).await, before)
}

async fn same_picture(site: Site<'_>) -> Result {
	let token = "sso-profile-sync-cy-access-token";
	let user_id = registered(site, SYNC, "cy", Some(b"cy-1")).await?;
	let (room_id, joined) = joined_room(site, &user_id, token).await?;
	let before = avatar(site, &user_id).await;

	account(site, SYNC, "cy").await?;

	expect_eq("avatar", avatar(site, &user_id).await, before)?;
	expect_member_events(site, token, &room_id, joined).await
}

async fn changed_picture(site: Site<'_>) -> Result {
	let user_id = registered(site, SYNC, "eve", Some(b"eve-1")).await?;
	let before = avatar(site, &user_id).await;

	site.stand_in.serve("eve", b"eve-2");
	account(site, SYNC, "eve").await?;

	expect_new_avatar(site, &user_id, before.as_deref(), b"eve-2").await
}

async fn avatar_filled(site: Site<'_>) -> Result {
	let user_id = registered(site, SYNC, "fay", None).await?;
	let picture = site.stand_in.serve("fay", b"fay-1");

	site.stand_in
		.claim("fay", Some("fay"), Some(picture));

	account(site, SYNC, "fay").await?;

	expect_avatar_bytes(site, &user_id, b"fay-1").await
}

async fn removal_kept(site: Site<'_>) -> Result {
	let user_id = registered(site, SYNC, "gil", Some(b"gil-1")).await?;

	site.services
		.profile
		.set_avatar_url(&user_id, None, None)
		.await?;

	site.stand_in.serve("gil", b"gil-2");
	account(site, SYNC, "gil").await?;

	expect_eq("avatar", avatar(site, &user_id).await, None)
}

async fn always_overwrites(site: Site<'_>) -> Result {
	let user_id = registered(site, ALWAYS, "hal", None).await?;

	site.services
		.profile
		.set_displayname(&user_id, Some("admin's edit"), None)
		.await?;

	account(site, ALWAYS, "hal").await?;

	expect_name(site, &user_id, "hal 💕").await
}

async fn lock_ignored(site: Site<'_>) -> Result {
	let user_id = registered(site, SYNC, "ida", None).await?;
	let admin = site.services.admin.user_is_admin(&user_id).await;
	let locked = site
		.services
		.server
		.config
		.profile
		.enable_set_displayname
		.is_false();

	expect_eq("admin, name lock", (admin, locked), (false, true))?;

	site.stand_in.claim("ida", Some("ida two"), None);
	account(site, SYNC, "ida").await?;

	expect_name(site, &user_id, "ida two 💕").await
}

async fn locked_sign_in(site: Site<'_>) -> Result {
	let user_id = registered(site, SYNC, "jo", None).await?;

	site.services
		.users
		.set_locked(&user_id, &site.services.globals.server_user);

	site.stand_in.claim("jo", Some("jo two"), None);

	let refused = sign_in(site, SYNC, "jo").await?.status();

	BoolExt::ok_or_else(!refused.is_success(), || err!("locked sign-in answered {refused}"))?;
	expect_name(site, &user_id, "jo 💕").await?;

	site.services.users.clear_locked(&user_id);
	account(site, SYNC, "jo").await?;

	expect_name(site, &user_id, "jo two 💕").await
}

/// A suspended account signs in with its profile untouched.
///
/// The first sign-in after the suspension takes the provider's name, and the
/// joined room gains exactly one member event carrying it.
#[tracing::instrument(level = "debug", skip_all)]
async fn suspended_sign_in(site: Site<'_>) -> Result {
	let token = "sso-profile-sync-wes-access-token";
	let (user_id, room_id, joined) = registered_in_room(site, "wes", token).await?;

	site.services
		.users
		.set_suspended(&user_id, &site.services.globals.server_user);

	site.stand_in.claim("wes", Some("wes two"), None);
	account(site, SYNC, "wes").await?;
	expect_name(site, &user_id, "wes 💕").await?;
	expect_member_events(site, token, &room_id, joined).await?;

	site.services.users.clear_suspended(&user_id);
	account(site, SYNC, "wes").await?;
	expect_name(site, &user_id, "wes two 💕").await?;
	expect_member_events(site, token, &room_id, joined.saturating_add(1)).await?;

	expect_member(site, token, &room_id, &user_id).await
}

/// An account linked to the provider by admin command keeps its own profile.
///
/// The second account has the default name and no avatar, and its first
/// sign-in claims no name, so nothing about it agrees with the provider at
/// either sign-in.
#[tracing::instrument(level = "debug", skip_all)]
async fn linked_account(site: Site<'_>) -> Result {
	let user_id = local_account(site, "kimown", Some("kim's own"), Some(b"kim-own")).await?;
	let before = profile(site, &user_id).await;

	associate(site, &user_id, "kim").await?;

	let linked = registered(site, SYNC, "kim", Some(b"kim-1")).await?;

	expect_eq("account", linked, user_id.clone())?;
	expect_eq("profile", profile(site, &user_id).await, before)?;

	let user_id = local_account(site, "kibown", None, None).await?;
	let before = profile(site, &user_id).await;
	let picture = site.stand_in.serve("kib", b"kib-1");

	associate(site, &user_id, "kib").await?;
	site.stand_in
		.claim("kib", None, Some(picture.clone()));

	account(site, SYNC, "kib").await?;
	site.stand_in
		.claim("kib", Some("kib two"), Some(picture));

	account(site, SYNC, "kib").await?;
	expect_eq("profile", profile(site, &user_id).await, before)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn local_account(
	site: Site<'_>,
	localpart: &str,
	displayname: Option<&str>,
	avatar: Option<&[u8]>,
) -> Result<OwnedUserId> {
	let services = site.services;
	let server_name = services.globals.server_name();
	let user_id = UserId::parse_with_server_name(localpart, server_name)?;

	services
		.users
		.full_register(Register {
			user_id: Some(&user_id),
			password: Some("a local account's password"),
			displayname,
			..Default::default()
		})
		.await?;

	if let Some(avatar) = avatar {
		let media_id = format!("{localpart}avatar");
		let mxc = Mxc { server_name, media_id: &media_id };

		services
			.media
			.create(&mxc, Some(&user_id), None, Some("image/png"), avatar)
			.await?;

		let mxc_uri: OwnedMxcUri = mxc.to_string().into();

		services
			.profile
			.set_avatar_url(&user_id, Some(&mxc_uri), None)
			.await?;
	}

	Ok(user_id)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn associate(site: Site<'_>, user_id: &UserId, sub: &str) -> Result {
	let command = format!("query oauth associate {SYNC} {user_id} --claim sub={sub}");

	accepted(site.services, &command).await
}

/// An account adopted from a migrated database keeps its own profile.
///
/// One adoption is stored as this release stores it, the other as the previous
/// release did.
#[tracing::instrument(level = "debug", skip_all)]
async fn adopted_account(site: Site<'_>) -> Result {
	adopted(site, "libown", "lib", false).await?;
	adopted(site, "lizown", "liz", true).await
}

/// Adopt `sub` onto a new account with the default name and no avatar, then
/// sign in with a name and picture claimed, which must leave its profile.
///
/// Adoption stores a session holding only the subject, so neither field has a
/// record. With `stored_before`, the session is left as the previous release
/// stored it.
#[tracing::instrument(level = "debug", skip_all)]
async fn adopted(site: Site<'_>, localpart: &str, sub: &str, stored_before: bool) -> Result {
	let user_id = local_account(site, localpart, None, None).await?;
	let before = profile(site, &user_id).await;
	let sess_id = format!("adopted{sub}");
	let user_info = UserInfo {
		sub: sub.to_owned(),
		..Default::default()
	};

	let session = Session {
		idp_id: Some(SYNC.to_owned()),
		sess_id: Some(sess_id.clone()),
		user_id: Some(user_id.clone()),
		user_info: Some(user_info.clone()),
		..Default::default()
	};

	site.services.oauth.sessions.put(&session).await;

	if stored_before {
		let stored = StoredSession {
			idp_id: Some(SYNC),
			sess_id: Some(&sess_id),
			access_token: None,
			user_id: Some(&user_id),
			user_info: Some(&user_info),
		};

		site.services.db["oauthid_session"].raw_put(&sess_id, Cbor(&stored));
	}

	let picture = site.stand_in.serve(sub, b"adopted");
	let renamed = format!("{sub} two");

	site.stand_in
		.claim(sub, Some(&renamed), Some(picture));

	let adopted = account(site, SYNC, sub).await?;

	expect_eq("account", adopted, user_id.clone())?;
	expect_eq("profile", profile(site, &user_id).await, before)
}

async fn stored_session(site: Site<'_>) -> Result {
	let user_id = registered(site, SYNC, "lu", Some(b"lu-1")).await?;
	let before = avatar(site, &user_id).await;

	upgraded_sign_in(site, SYNC, "lu").await?;
	expect_eq("unchanged avatar", avatar(site, &user_id).await, before.clone())?;

	site.stand_in.serve("lu", b"lu-2");
	account(site, SYNC, "lu").await?;

	expect_new_avatar(site, &user_id, before.as_deref(), b"lu-2").await
}

async fn second_provider(site: Site<'_>) -> Result {
	let user_id = registered(site, SYNC, "max", None).await?;
	let second = Claims {
		username: Some("max".to_owned()),
		name: Some("maxwell".to_owned()),
		picture: None,
	};

	site.stand_in.claim_as("maxwell", second);

	let linked = account(site, LINKED, "maxwell").await?;

	account(site, LINKED, "maxwell").await?;
	expect_eq("linked account", linked, user_id.clone())?;
	expect_name(site, &user_id, "max 💕").await?;

	site.stand_in.claim("max", Some("max a"), None);
	account(site, SYNC, "max").await?;
	account(site, LINKED, "maxwell").await?;

	expect_name(site, &user_id, "max a 💕").await
}

async fn denylisted(site: Site<'_>) -> Result {
	site.stand_in.serve("neo", b"neo-1");

	let picture = format!("{}/picture/neo", site.stand_in.elsewhere);

	site.stand_in
		.claim("neo", Some("neo"), Some(picture));

	let user_id = account(site, SYNC, "neo").await?;

	account(site, SYNC, "neo").await?;
	expect_eq("avatar", avatar(site, &user_id).await, None)?;
	expect_eq("requests", site.stand_in.fetched("neo"), 0)
}

async fn stored_session_filled(site: Site<'_>) -> Result {
	let user_id = registered(site, SYNC, "ola", Some(b"ola-1")).await?;

	site.services
		.profile
		.set_avatar_url(&user_id, None, None)
		.await?;

	upgraded_sign_in(site, SYNC, "ola").await?;

	expect_avatar_bytes(site, &user_id, b"ola-1").await
}

async fn never(site: Site<'_>) -> Result {
	avatar_untouched(site, NEVER, "pia", "pia 💕").await
}

async fn names_only(site: Site<'_>) -> Result {
	avatar_untouched(site, NAMES, "quin", "quin two 💕").await
}

async fn empty_picture(site: Site<'_>) -> Result {
	let user_id = registered(site, SYNC, "ema", Some(b"ema-1")).await?;

	site.stand_in.serve("ema", b"");
	account(site, SYNC, "ema").await?;

	expect_avatar_bytes(site, &user_id, b"ema-1").await
}

/// A picture route redirecting to another path on the provider's origin.
///
/// The redirect stays on the origin, so it is followed without the denylist and
/// the picture imports.
#[tracing::instrument(level = "debug", skip_all)]
async fn redirect_on_origin(site: Site<'_>) -> Result {
	let picture = site.stand_in.serve("rho", b"rho-1");
	let user_id = redirected(site, "rho", picture).await?;

	expect_avatar_bytes(site, &user_id, b"rho-1").await
}

/// Sign `sub` in, registering it, with a picture claim that redirects to
/// `target`.
///
/// The redirect is served on the provider's origin.
#[tracing::instrument(level = "debug", skip_all)]
async fn redirected(site: Site<'_>, sub: &str, target: String) -> Result<OwnedUserId> {
	let redirect = site.stand_in.redirect(sub, target);

	site.stand_in
		.claim(sub, Some(sub), Some(redirect));

	account(site, SYNC, sub).await
}

/// A picture route on the provider's origin redirecting to a denylisted one.
///
/// The hop leaving the origin is screened, so the picture there is never
/// requested and the account stays without an avatar.
#[tracing::instrument(level = "debug", skip_all)]
async fn redirect_off_origin(site: Site<'_>) -> Result {
	site.stand_in.serve("sam", b"sam-1");

	let user_id = redirected(site, "sam", elsewhere(site, "sam")).await?;

	expect_eq("avatar", avatar(site, &user_id).await, None)?;
	expect_eq("requests", site.stand_in.fetched("sam"), 0)
}

fn elsewhere(site: Site<'_>, key: &str) -> String {
	format!("{}/picture/{key}", site.stand_in.elsewhere)
}

/// A name and a picture changed at one sign-in reach each joined room as one
/// member event carrying both.
///
/// The room's member state must hold the new name and the new avatar, and the
/// room exactly one member event more than before.
#[tracing::instrument(level = "debug", skip_all)]
async fn both_changed(site: Site<'_>) -> Result {
	let token = "sso-profile-sync-uma-access-token";
	let user_id = registered(site, SYNC, "uma", Some(b"uma-1")).await?;
	let (room_id, joined) = joined_room(site, &user_id, token).await?;
	let before = avatar(site, &user_id).await;
	let picture = site.stand_in.serve("uma", b"uma-2");

	site.stand_in
		.claim("uma", Some("uma two"), Some(picture));

	account(site, SYNC, "uma").await?;
	expect_name(site, &user_id, "uma two 💕").await?;
	expect_new_avatar(site, &user_id, before.as_deref(), b"uma-2").await?;
	expect_member_events(site, token, &room_id, joined.saturating_add(1)).await?;

	expect_member(site, token, &room_id, &user_id).await
}

async fn expect_member(site: Site<'_>, token: &str, room: &RoomId, user: &UserId) -> Result {
	let path = format!("rooms/{room}/state/m.room.member/{user}");
	let member = harness(site, token).get(&path).await?;
	let (name, after) = profile(site, user).await;
	let carried = (member["displayname"].as_str(), member["avatar_url"].as_str());
	let profile = (name.as_deref(), after.as_deref().map(MxcUri::as_str));

	expect_eq("member event", carried, profile)
}

/// Under "always", an avatar the user cleared returns as the media last
/// imported for the unchanged picture.
///
/// That sign-in stores no new media. Once the imported media is deleted, the
/// next sign-in stores the picture anew rather than set the missing media.
#[tracing::instrument(level = "debug", skip_all)]
async fn picture_reused(site: Site<'_>) -> Result {
	let user_id = registered(site, ALWAYS, "val", Some(b"val-1")).await?;
	let imported = avatar(site, &user_id).await;
	let media = media_count(site, &user_id).await?;
	let clear = async || {
		site.services
			.profile
			.set_avatar_url(&user_id, None, None)
			.await
	};

	clear().await?;
	account(site, ALWAYS, "val").await?;
	expect_eq("avatar", avatar(site, &user_id).await, imported.clone())?;
	expect_eq("media", media_count(site, &user_id).await?, media)?;

	let imported_mxc = imported
		.as_deref()
		.map(Mxc::try_from)
		.transpose()?
		.ok_or_else(|| err!("no avatar imported"))?;

	site.services.media.delete(&imported_mxc).await?;
	clear().await?;
	account(site, ALWAYS, "val").await?;

	expect_new_avatar(site, &user_id, imported.as_deref(), b"val-1").await
}

/// A picture route on the provider's origin redirecting to another origin the
/// screen admits.
///
/// The second server's denylist is empty, so the screened hop goes through and
/// the picture imports.
#[tracing::instrument(level = "debug", skip_all)]
async fn redirect_admitted(site: Site<'_>) -> Result {
	site.stand_in.serve("tam", b"tam-1");

	let user_id = redirected(site, "tam", elsewhere(site, "tam")).await?;

	expect_avatar_bytes(site, &user_id, b"tam-1").await
}

/// A picture route on the provider's origin redirecting to another origin
/// whose own redirect names a location no client can resolve.
///
/// That second redirect carries an image body, which must not become the
/// avatar: the redirect is a failed fetch.
#[tracing::instrument(level = "debug", skip_all)]
async fn redirect_unresolvable(site: Site<'_>) -> Result {
	site.stand_in.serve("ula", b"ula-1");
	site.stand_in
		.redirect("ula", "http://[".to_owned());

	let unresolvable = format!("{}/redirect/ula", site.stand_in.elsewhere);
	let user_id = redirected(site, "ulb", unresolvable).await?;

	expect_eq("avatar", avatar(site, &user_id).await, None)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn media_count(site: Site<'_>, user_id: &UserId) -> Result<usize> {
	site.services
		.media
		.user_media(user_id)
		.await
		.map(|media| media.len())
}

/// Register `sub` at `idp` and change its name and picture, then check the
/// next sign-in keeps the first avatar and does not fetch the picture again.
///
/// Registration imports the first picture whatever the provider's
/// `update_avatar`. The expected display name, `name`, depends on the
/// provider's `update_displayname`.
#[tracing::instrument(level = "debug", skip_all)]
async fn avatar_untouched(site: Site<'_>, idp: &str, sub: &str, name: &str) -> Result {
	let user_id = registered(site, idp, sub, Some(b"first")).await?;
	let fetched = site.stand_in.fetched(sub);

	expect_avatar_bytes(site, &user_id, b"first").await?;

	let picture = site.stand_in.serve(sub, b"second");
	let renamed = format!("{sub} two");

	site.stand_in
		.claim(sub, Some(&renamed), Some(picture));

	account(site, idp, sub).await?;
	expect_avatar_bytes(site, &user_id, b"first").await?;
	expect_eq("requests", site.stand_in.fetched(sub), fetched)?;

	expect_name(site, &user_id, name).await
}

/// Register `sub` at `idp`, named after itself.
///
/// The stand-in serves `picture` on the provider's origin and claims its URL.
/// Without `picture`, it omits the claim.
#[tracing::instrument(level = "debug", skip_all)]
async fn registered(
	site: Site<'_>,
	idp: &str,
	sub: &str,
	picture: Option<&[u8]>,
) -> Result<OwnedUserId> {
	let picture = picture.map(|bytes| site.stand_in.serve(sub, bytes));

	site.stand_in.claim(sub, Some(sub), picture);
	account(site, idp, sub).await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn account(site: Site<'_>, idp: &str, sub: &str) -> Result<OwnedUserId> {
	let response = sign_in(site, idp, sub).await?;

	signed_in(site.services, &response).await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn sign_in(site: Site<'_>, idp: &str, sub: &str) -> Result<Response> {
	let grant = authorize(site.client, site.base, idp, CLIENT).await?;

	callback(site, idp, sub, &grant).await
}

async fn callback(site: Site<'_>, idp: &str, sub: &str, grant: &Grant) -> Result<Response> {
	let callback = format!("{}/{CALLBACK}/{idp}", site.base);
	let code = format!("{sub}.{}", grant.nonce);

	complete(site.client, &callback, grant, &code).await
}

/// Rewrite `sub`'s session at `idp` as the previous release stored it, then
/// sign in again.
///
/// The rewrite is read back first, so a fixture that does not decode fails
/// here rather than as the sign-in's error.
#[tracing::instrument(level = "debug", skip_all)]
async fn upgraded_sign_in(site: Site<'_>, idp: &str, sub: &str) -> Result<OwnedUserId> {
	let sessions = &site.services.oauth.sessions;
	let provider = site.services.oauth.providers.get(idp).await?;
	let unique_id = unique_id_sub((&provider, sub))?;
	let sess_id = sessions
		.get_sess_id_by_unique_id(&unique_id)
		.await?;

	let session = sessions.get(&sess_id).await?;
	let stored = StoredSession {
		idp_id: session.idp_id.as_deref(),
		sess_id: session.sess_id.as_deref(),
		access_token: session.access_token.as_deref(),
		user_id: session.user_id.as_deref(),
		user_info: session.user_info.as_ref(),
	};

	site.services.db["oauthid_session"].raw_put(&sess_id, Cbor(&stored));
	sessions.get(&sess_id).await?;

	account(site, idp, sub).await
}

/// Open a session for `user_id` under `token` and create a room it alone joins.
///
/// Returns the room with how many member events it holds, so a case can count
/// the ones a later sign-in adds.
#[tracing::instrument(level = "debug", skip_all)]
async fn joined_room(
	site: Site<'_>,
	user_id: &UserId,
	token: &str,
) -> Result<(OwnedRoomId, usize)> {
	let device = NewDevice {
		access_token: Some(token),
		..Default::default()
	};

	site.services
		.users
		.create_device(user_id, device)
		.await?;

	let harness = harness(site, token);
	let room_id = harness.create_room(&json!({})).await?;
	let joined = harness.member_events(&room_id).await?;

	Ok((room_id, joined))
}

fn harness<'a>(site: Site<'a>, token: &'a str) -> Harness<'a> {
	Harness {
		services: site.services,
		base: site.base,
		token,
	}
}

async fn profile(site: Site<'_>, user_id: &UserId) -> Profile {
	join(displayname(site, user_id), avatar(site, user_id)).await
}

async fn displayname(site: Site<'_>, user_id: &UserId) -> Option<String> {
	site.services
		.profile
		.displayname(user_id)
		.await
		.ok()
}

async fn avatar(site: Site<'_>, user_id: &UserId) -> Option<OwnedMxcUri> {
	site.services
		.profile
		.avatar_url(user_id)
		.await
		.ok()
}

#[tracing::instrument(level = "debug", skip_all)]
async fn avatar_bytes(site: Site<'_>, user_id: &UserId) -> Result<AvatarBytes> {
	let Some(avatar_url) = avatar(site, user_id).await else {
		return Ok(None);
	};

	let mxc = Mxc::try_from(&*avatar_url)?;

	site.services
		.media
		.get_stored(&mxc)
		.await
		.map(|media| Some(media.content))
}

async fn expect_name(site: Site<'_>, user_id: &UserId, name: &str) -> Result {
	let found = displayname(site, user_id).await;

	expect_eq("name", found.as_deref(), Some(name))
}

async fn expect_member_events(
	site: Site<'_>,
	token: &str,
	room_id: &RoomId,
	expected: usize,
) -> Result {
	let members = harness(site, token)
		.member_events(room_id)
		.await?;

	expect_eq("member events", members, expected)
}

async fn expect_avatar_bytes(site: Site<'_>, user_id: &UserId, bytes: &[u8]) -> Result {
	let found = avatar_bytes(site, user_id).await?;

	expect_eq("avatar", found.as_deref(), Some(bytes))
}

async fn expect_new_avatar(
	site: Site<'_>,
	user_id: &UserId,
	before: Option<&MxcUri>,
	bytes: &[u8],
) -> Result {
	let after = avatar(site, user_id).await;

	BoolExt::ok_or_else(after.as_deref() != before, || err!("the avatar stayed {before:?}"))?;
	expect_avatar_bytes(site, user_id, bytes).await
}
