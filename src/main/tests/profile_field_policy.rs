#![cfg(test)]

use reqwest::{Method, RequestBuilder, Response, StatusCode};
use serde_json::{Value, from_str, json};
use tuwunel_core::{
	Err, Result,
	ruma::{OwnedUserId, UserId},
};
use tuwunel_service::{
	Services,
	users::{LoginTokenPurpose, NewDevice, PASSWORD_DISABLED, Register},
};

use self::{
	answered::answered,
	appservice::{Bridge, register_appservice},
	client::{Client, PASSWORD, accepted, field, register, register_account},
	fixture::boot,
	login::{expect_signed_in, password_login},
	refused::refused,
};

mod appservice;
mod client;

mod fixture;

#[path = "client/answered.rs"]
mod answered;

#[path = "client/get.rs"]
mod get;

#[expect(dead_code, reason = "only a password sign-in is needed here")]
#[path = "fixture/login.rs"]
mod login;

#[path = "client/refused.rs"]
mod refused;

struct Field {
	name: &'static str,
	capability: &'static str,
	option: &'static str,
	value: &'static str,
	on_account_page: bool,
}

const USER_TOKEN: &str = "profile-field-write-policy-user-token";
const ADMIN_TOKEN: &str = "profile-field-write-policy-admin-token";
const REQUESTER_TOKEN: &str = "profile-lookup-requester-access-token";
const BRIDGE_TOKEN: &str = "profile-field-write-policy-bridge-token";
const PASSWORDLESS_TOKEN: &str = "profile-field-passwordless-user-token";
const UNKNOWN_TOKEN: &str = "profile-field-token-nobody-was-given";
const CUSTOM: &str = "com.example.x";
const PAGE_DISPLAYNAME: &str = "Account Page Name";
const SMUGGLED_DISPLAYNAME: &str = "{avatar_field} {tok}";
const SMUGGLED_SHOWN: &str = "&#123;avatar_field&#125; &#123;tok&#125;";

/// Whether this build supports the account management page.
///
/// Without `oidc`, enabling native authentication prevents startup, so the
/// page's options and checks apply only where it exists.
const ACCOUNT_PAGE: bool = cfg!(feature = "oidc");

const BRIDGE: Bridge<'static> = Bridge {
	id: "profile-field-policy",
	token: BRIDGE_TOKEN,
	sender_localpart: "profile_bridge",
	users: Some("^@profile_(policy_user|absent):.*$"),
	aliases: None,
};

const DISPLAYNAME: Field = Field {
	name: "displayname",
	capability: "m.set_displayname",
	option: "profile.enable_set_displayname=false",
	value: "policy",
	on_account_page: true,
};

const AVATAR_URL: Field = Field {
	name: "avatar_url",
	capability: "m.set_avatar_url",
	option: "profile.enable_set_avatar_url=false",
	value: "mxc://localhost/policy",
	on_account_page: false,
};

#[test]
fn profile_writes_follow_the_policy() -> Result {
	boot("profile-field-enabled", ["logging.enable=false"], enabled)?;
	boot_disabled(&DISPLAYNAME, &AVATAR_URL)?;
	boot_disabled(&AVATAR_URL, &DISPLAYNAME)?;

	boot(
		"profile-field-no-writes",
		["logging.enable=false", DISPLAYNAME.option, AVATAR_URL.option],
		all_disabled,
	)
}

/// Profile reads are refused with 403 to users who share no room with the owner.
///
/// The owner, users sharing a room, and appservices can still read them.
#[test]
fn profile_lookups_require_a_shared_room() -> Result {
	let options = [
		"logging.enable=false",
		"profile.require_auth=true",
		"profile.limit_requests_to_users_who_share_rooms=true",
	];

	boot("profile-lookup-shared-rooms", options, lookups)
}

/// An unset display name or avatar is an empty 200 for the profile's owner and
/// a 404 for everyone else.
///
/// The specification asks for the 404. The owner's two reads are the ones that
/// clients and bridges in use take an error from as the end of their work.
#[test]
fn unset_fields_answer_by_owner() -> Result {
	boot("profile-field-unset", ["logging.enable=false"], unset)
}

async fn enabled(services: &Services, base: &str) -> Result {
	let (user_id, client) = account(services, base, "profile_policy_user", USER_TOKEN).await?;

	assert_field(&client, &user_id, &DISPLAYNAME, StatusCode::OK).await?;
	assert_field(&client, &user_id, &AVATAR_URL, StatusCode::OK).await?;

	let both = json!({
		DISPLAYNAME.name: DISPLAYNAME.value,
		AVATAR_URL.name: AVATAR_URL.value,
	});

	assert_replace(&client, &profile_path(&user_id), &both).await?;
	passwordless(services, base).await
}

/// With guest registration off, an account without a password may change its
/// avatar.
///
/// A bot is often made that way. Its empty password is also what marks a guest,
/// so the limit on guests must not reach it on a server that takes none.
async fn passwordless(services: &Services, base: &str) -> Result {
	let server_name = services.globals.server_name();
	let user_id = UserId::parse_with_server_name("profile_passwordless", server_name)?;
	let registration = Register {
		user_id: Some(&user_id),
		..Default::default()
	};

	let device = NewDevice {
		access_token: Some(PASSWORDLESS_TOKEN),
		..Default::default()
	};

	services.users.full_register(registration).await?;
	services
		.users
		.create_device(&user_id, device)
		.await?;

	assert_eq!(services.users.password_hash(&user_id).await?, PASSWORD_DISABLED);

	let client = Client {
		services,
		base,
		token: PASSWORDLESS_TOKEN,
	};

	assert_field(&client, &user_id, &AVATAR_URL, StatusCode::OK).await
}

fn boot_disabled(blocked: &Field, open: &Field) -> Result {
	// Native authentication serves the account management page.
	let page = [
		r#"well_known.client="https://localhost""#,
		"authentication.oidc.native_auth=true",
	];

	let options = ["logging.enable=false", blocked.option]
		.into_iter()
		.chain(ACCOUNT_PAGE.then_some(page).into_iter().flatten());

	boot(
		&format!("profile-field-no-{}", blocked.name),
		options,
		async |services, base| disabled(services, base, blocked, open).await,
	)
}

async fn disabled(services: &Services, base: &str, blocked: &Field, open: &Field) -> Result {
	let (user_id, client) = account(services, base, "profile_policy_user", USER_TOKEN).await?;
	let save_status = if blocked.on_account_page {
		StatusCode::FORBIDDEN
	} else {
		StatusCode::OK
	};

	assert_field(&client, &user_id, blocked, StatusCode::FORBIDDEN).await?;
	assert_field(&client, &user_id, open, StatusCode::OK).await?;
	assert_closed_replace(&client, &user_id, blocked).await?;

	let (admin_id, admin) = account(services, base, "profile_policy_admin", ADMIN_TOKEN).await?;

	services.admin.make_user_admin(&admin_id).await?;

	assert_field(&admin, &admin_id, blocked, StatusCode::OK).await?;

	let set_blocked = json!({ blocked.name: blocked.value });

	assert_replace(&admin, &profile_path(&admin_id), &set_blocked).await?;

	if ACCOUNT_PAGE {
		assert_page(services, base, &user_id, save_status).await?;
		assert_page(services, base, &admin_id, StatusCode::OK).await?;
	}

	register_appservice(services, &BRIDGE).await?;

	let bridge = Client { services, base, token: BRIDGE_TOKEN };
	let masquerade = format!("{}?user_id={user_id}", field_path(&user_id, blocked));

	assert_field_at(&bridge, &masquerade, blocked, StatusCode::OK).await?;

	let masquerade = format!("{}?user_id={user_id}", profile_path(&user_id));

	assert_replace(&bridge, &masquerade, &set_blocked).await
}

async fn all_disabled(services: &Services, base: &str) -> Result {
	let (user_id, client) = account(services, base, "profile_policy_user", USER_TOKEN).await?;

	assert_field(&client, &user_id, &DISPLAYNAME, StatusCode::FORBIDDEN).await?;
	assert_field(&client, &user_id, &AVATAR_URL, StatusCode::FORBIDDEN).await
}

async fn lookups(services: &Services, base: &str) -> Result {
	let (owner_id, owner) = account(services, base, "profile_owner", USER_TOKEN).await?;
	let (requester_id, requester) =
		account(services, base, "profile_requester", REQUESTER_TOKEN).await?;

	assert_reads(&requester, &owner_id, StatusCode::FORBIDDEN).await?;
	assert_read(&owner, &profile_path(&owner_id), StatusCode::OK).await?;

	let unset = client_url(base, "v3", &field_path(&owner_id, &AVATAR_URL));
	let whole = client_url(base, "v3", &profile_path(&owner_id));

	for (token, status, errcode) in [
		(None, StatusCode::UNAUTHORIZED, "M_MISSING_TOKEN"),
		(Some(UNKNOWN_TOKEN), StatusCode::UNAUTHORIZED, "M_UNKNOWN_TOKEN"),
		(Some(REQUESTER_TOKEN), StatusCode::FORBIDDEN, "M_FORBIDDEN"),
	] {
		assert_refused(services, &unset, token, status, errcode).await?;
		assert_refused(services, &whole, token, status, errcode).await?;
	}

	register_appservice(services, &BRIDGE).await?;

	let bridge = Client { services, base, token: BRIDGE_TOKEN };

	assert_reads(&bridge, &owner_id, StatusCode::OK).await?;

	let room_id = owner
		.create_room(&json!({ "preset": "private_chat", "invite": [&requester_id] }))
		.await?;

	requester
		.post(&format!("rooms/{room_id}/join"), &json!({}))
		.await?;

	assert_reads(&requester, &owner_id, StatusCode::OK).await
}

async fn unset(services: &Services, base: &str) -> Result {
	let owner_id = register_account(services, "profile_owner", PASSWORD).await?;
	let (status, login) = password_login(services, base, &owner_id, PASSWORD).await?;

	expect_signed_in(&owner_id, status, &login)?;

	let owner = Client {
		services,
		base,
		token: field(&login, "access_token")?,
	};

	let (ghost_id, _) = account(services, base, "profile_policy_user", ADMIN_TOKEN).await?;
	let (bot_id, _) = account(services, base, "profile_bridge", PASSWORDLESS_TOKEN).await?;

	register(services, "profile_requester", REQUESTER_TOKEN).await?;
	register_appservice(services, &BRIDGE).await?;

	starts_a_session(&owner, &owner_id).await?;

	let bridge = Client { services, base, token: BRIDGE_TOKEN };
	let masquerade = format!("?user_id={ghost_id}");

	sets_an_avatar(&bridge, &ghost_id, &masquerade).await?;
	sets_an_avatar(&bridge, &ghost_id, "").await?;
	sets_an_avatar(&bridge, &bot_id, "").await?;

	hides_from_others(&owner, &owner_id).await?;
	reads_null_as_unset(&owner, &owner_id).await?;
	shows_to_everyone(&owner, &owner_id).await
}

/// Element Classic iOS reads its own name and avatar before its first sync.
///
/// An error from either ends the start of the session, whether or not the
/// account still has the name it was registered with.
async fn starts_a_session(owner: &Client<'_>, owner_id: &UserId) -> Result {
	let registered = owner
		.services
		.profile
		.displayname(owner_id)
		.await?;

	reads_own_fields(owner, owner_id, &json!({ DISPLAYNAME.name: registered })).await?;
	clear(owner, owner_id, "").await?;
	reads_own_fields(owner, owner_id, &json!({})).await
}

/// The owner reads its name, then its unset avatar, on both released paths.
///
/// Element Classic iOS still uses the older one.
async fn reads_own_fields(owner: &Client<'_>, owner_id: &UserId, name: &Value) -> Result {
	for version in ["r0", "v3"] {
		for (field, expected) in [(&DISPLAYNAME, name), (&AVATAR_URL, &json!({}))] {
			let url = client_url(owner.base, version, &field_path(owner_id, field));

			assert_shown(owner.services, &url, Some(owner.token), expected).await?;
		}
	}

	Ok(())
}

/// A bridge on mautrix-go before v0.32.0 reads its ghost's avatar before
/// setting it.
///
/// An error from the read ends the update, and the ghost never gets an avatar.
async fn sets_an_avatar(bridge: &Client<'_>, user_id: &UserId, query: &str) -> Result {
	let token = Some(bridge.token);
	let url = |field| bridge.url(&format!("{}{query}", field_path(user_id, field)));

	clear(bridge, user_id, query).await?;

	for field in [&DISPLAYNAME, &AVATAR_URL] {
		assert_shown(bridge.services, &url(field), token, &json!({})).await?;
	}

	let url = url(&AVATAR_URL);
	let avatar = json!({ AVATAR_URL.name: AVATAR_URL.value });
	let set = bridge.request(Method::PUT, &url, &avatar).await?;

	answered(set, StatusCode::OK).await?;

	assert_shown(bridge.services, &url, token, &avatar).await
}

/// Another user, a bridge outside its namespace, a caller without a token and
/// one whose token is not accepted all get the 404 for an unset field.
///
/// The last pins that the route serves a refused token as anonymous, so an
/// owner whose token has died gets the 404 as well. A field that never had the
/// 200 gives its owner the 404 too.
async fn hides_from_others(owner: &Client<'_>, owner_id: &UserId) -> Result {
	let missing = async |token, name| assert_missing(owner, owner_id, token, name).await;

	for token in [Some(REQUESTER_TOKEN), Some(BRIDGE_TOKEN), Some(UNKNOWN_TOKEN), None] {
		missing(token, DISPLAYNAME.name).await?;
		missing(token, AVATAR_URL.name).await?;
	}

	missing(Some(owner.token), "m.tz").await?;
	missing(Some(owner.token), CUSTOM).await
}

/// A stored null reads as an unset field where the field cannot hold one.
///
/// A custom field may hold any JSON, so its null is a value.
async fn reads_null_as_unset(owner: &Client<'_>, owner_id: &UserId) -> Result {
	let services = owner.services;
	let rows = &services.db["useridprofilekey_value"];
	let url = |name| owner.url(&format!("{}/{name}", profile_path(owner_id)));

	for name in [DISPLAYNAME.name, AVATAR_URL.name, "m.tz", CUSTOM] {
		rows.put_raw((owner_id, name), b"null");
	}

	for name in [DISPLAYNAME.name, AVATAR_URL.name] {
		assert_shown(services, &url(name), Some(owner.token), &json!({})).await?;
		assert_missing(owner, owner_id, Some(REQUESTER_TOKEN), name).await?;
	}

	assert_missing(owner, owner_id, Some(owner.token), "m.tz").await?;

	assert_shown(services, &url(CUSTOM), Some(REQUESTER_TOKEN), &json!({ CUSTOM: null })).await
}

/// A set field reads the same for every caller, and an unknown user is a 404.
///
/// The five callers are the owner, another user, a bridge outside its
/// namespace, one whose token is not accepted and one without a token. The
/// unknown user is in the bridge's namespace, where an existing one's unset
/// field would be a 200.
async fn shows_to_everyone(owner: &Client<'_>, owner_id: &UserId) -> Result {
	let services = owner.services;
	let nobody = UserId::parse_with_server_name("profile_absent", owner_id.server_name())?;

	for field in [&DISPLAYNAME, &AVATAR_URL] {
		let url = owner.url(&field_path(owner_id, field));
		let value = json!({ field.name: field.value });
		let set = owner.request(Method::PUT, &url, &value).await?;

		answered(set, StatusCode::OK).await?;

		for token in [
			Some(owner.token),
			Some(REQUESTER_TOKEN),
			Some(BRIDGE_TOKEN),
			Some(UNKNOWN_TOKEN),
			None,
		] {
			assert_shown(services, &url, token, &value).await?;
			assert_missing(owner, &nobody, token, field.name).await?;
		}
	}

	Ok(())
}

async fn clear(client: &Client<'_>, user_id: &UserId, query: &str) -> Result {
	for field in [&DISPLAYNAME, &AVATAR_URL] {
		let url = client.url(&format!("{}{query}", field_path(user_id, field)));
		let cleared = client
			.request(Method::DELETE, &url, &json!({}))
			.await?;

		answered(cleared, StatusCode::OK).await?;
	}

	Ok(())
}

async fn assert_missing(
	client: &Client<'_>,
	user_id: &UserId,
	token: Option<&str>,
	name: &str,
) -> Result {
	let url = client.url(&format!("{}/{name}", profile_path(user_id)));

	assert_refused(client.services, &url, token, StatusCode::NOT_FOUND, "M_NOT_FOUND").await
}

async fn assert_refused(
	services: &Services,
	url: &str,
	token: Option<&str>,
	status: StatusCode,
	errcode: &str,
) -> Result {
	let reply = read(services, url, token).await?;

	refused(reply, status, errcode).await.map(drop)
}

async fn assert_shown(
	services: &Services,
	url: &str,
	token: Option<&str>,
	expected: &Value,
) -> Result {
	let reply = read(services, url, token).await?;
	let shown: Value = from_str(&answered(reply, StatusCode::OK).await?)?;

	assert_eq!(&shown, expected, "{url} with {token:?}");

	Ok(())
}

async fn read(services: &Services, url: &str, token: Option<&str>) -> Result<Response> {
	let request = services.client.clients.default.get(url);
	let response = token
		.into_iter()
		.fold(request, RequestBuilder::bearer_auth)
		.send()
		.await?;

	Ok(response)
}

fn client_url(base: &str, version: &str, path: &str) -> String {
	format!("{base}/_matrix/client/{version}/{path}")
}

/// The profile route and the display name route answer with the expected status.
///
/// The two are separate routes, each with its own check.
async fn assert_reads(client: &Client<'_>, user_id: &UserId, expected: StatusCode) -> Result {
	assert_read(client, &profile_path(user_id), expected).await?;
	assert_read(client, &field_path(user_id, &DISPLAYNAME), expected).await
}

async fn assert_read(client: &Client<'_>, path: &str, expected: StatusCode) -> Result {
	let response = client
		.request(Method::GET, &client.url(path), &json!({}))
		.await?;

	let body = answered(response, expected).await?;

	from_str::<Value>(&body)?; // A refusal must be JSON too.

	Ok(())
}

async fn account<'a>(
	services: &'a Services,
	base: &'a str,
	localpart: &str,
	token: &'a str,
) -> Result<(OwnedUserId, Client<'a>)> {
	let user_id = register(services, localpart, token).await?;

	Ok((user_id, Client { services, base, token }))
}

async fn assert_field(
	client: &Client<'_>,
	user_id: &UserId,
	field: &Field,
	status: StatusCode,
) -> Result {
	assert_field_at(client, &field_path(user_id, field), field, status).await
}

/// A replace may restate the closed field's stored value, or leave it unset,
/// but may not change, set or clear it.
///
/// A refused replace changes nothing, a new custom field included.
async fn assert_closed_replace(client: &Client<'_>, user_id: &UserId, blocked: &Field) -> Result {
	let path = profile_path(user_id);
	let stored = client.get(&path).await?;
	let restated = with_field(stored.clone(), "com.example.note", json!("x"));

	assert_replace(client, &path, &restated).await?;

	let changed = with_field(restated.clone(), blocked.name, json!(blocked.value));

	assert_replace_refused(client, &path, &changed).await?;

	let after = client.get(&path).await?;

	if after != restated {
		return Err!(
			"{user_id}'s profile was {after} after a refused replace, expected {restated}"
		);
	}

	if stored.get(blocked.name).is_none() {
		return Ok(());
	}

	assert_replace_refused(client, &path, &without_field(&restated, blocked.name)).await
}

async fn assert_replace(client: &Client<'_>, path: &str, profile: &Value) -> Result {
	let replaced = client
		.request(Method::PUT, &client.url(path), profile)
		.await?;

	answered(replaced, StatusCode::OK).await.map(drop)
}

async fn assert_replace_refused(client: &Client<'_>, path: &str, profile: &Value) -> Result {
	let replaced = client
		.request(Method::PUT, &client.url(path), profile)
		.await?;

	refused(replaced, StatusCode::FORBIDDEN, "M_FORBIDDEN").await?;

	Ok(())
}

fn with_field(mut profile: Value, name: &str, value: Value) -> Value {
	profile[name] = value;
	profile
}

fn without_field(profile: &Value, name: &str) -> Value {
	let fields = profile
		.as_object()
		.into_iter()
		.flatten()
		.filter(|(key, _)| *key != name)
		.map(|(key, value)| (key.clone(), value.clone()));

	Value::Object(fields.collect())
}

fn profile_path(user_id: &UserId) -> String { format!("profile/{user_id}") }

fn field_path(user_id: &UserId, field: &Field) -> String {
	format!("profile/{user_id}/{}", field.name)
}

async fn assert_field_at(
	client: &Client<'_>,
	path: &str,
	field: &Field,
	status: StatusCode,
) -> Result {
	assert_capability(client, field, status == StatusCode::OK).await?;

	let url = client.url(path);
	let body = json!({ field.name: field.value });

	let set = client.request(Method::PUT, &url, &body).await?;

	answered(set, status).await?;

	let clear = client
		.request(Method::DELETE, &url, &json!({}))
		.await?;

	answered(clear, status).await.map(drop)
}

async fn assert_capability(client: &Client<'_>, field: &Field, expected: bool) -> Result {
	let response = client
		.request(Method::GET, &client.url("capabilities"), &json!({}))
		.await?;

	let response = accepted(response).await?;
	let capabilities = &response["capabilities"];
	let enabled = capabilities[field.capability]["enabled"].as_bool();
	let disallowed = capabilities["m.profile_fields"]["disallowed"]
		.as_array()
		.is_some_and(|fields| fields.iter().any(|name| name == field.name));

	if enabled != Some(expected) || disallowed == expected {
		return Err!(
			"{} capabilities were {capabilities}, expected {} enabled={expected} and {} in \
			 m.profile_fields disallowed={}",
			field.name,
			field.capability,
			field.name,
			!expected
		);
	}

	Ok(())
}

/// The account management page offers its display name form only to a user who
/// may change the name, and its save writes the name only for that user.
///
/// `status` is the save's, 200 for a user who may change the name. The stored
/// name spells two of the page's placeholders, which the page must show as
/// written. A refused save consumes the login token like an accepted one, so
/// each call mints its own.
async fn assert_page(
	services: &Services,
	base: &str,
	user_id: &UserId,
	status: StatusCode,
) -> Result {
	let editable = status == StatusCode::OK;
	let token = format!("profile-field-policy-page-token-{}", user_id.localpart());
	let _expires_in =
		services
			.users
			.create_login_token(user_id, &token, LoginTokenPurpose::Account);

	let http = &services.client.clients.default;
	let url = format!("{base}/_tuwunel/oidc/account_callback");
	let open = [("action", "org.matrix.profile"), ("loginToken", token.as_str())];

	services
		.profile
		.set_displayname(user_id, Some(SMUGGLED_DISPLAYNAME), None)
		.await?;

	let page = http
		.get(&url)
		.query(&open)
		.send()
		.await?
		.error_for_status()?
		.text()
		.await?;

	let offered = page.contains(r#"name="displayname""#);

	if offered != editable {
		return Err!("{user_id}'s profile page offered the form={offered}, expected {editable}");
	}

	if !page.contains(SMUGGLED_SHOWN) {
		return Err!("{user_id}'s profile page did not show {SMUGGLED_DISPLAYNAME:?} as written");
	}

	let save = [open[0], open[1], ("displayname", PAGE_DISPLAYNAME)];
	let saved = http.post(&url).form(&save).send().await?;

	answered(saved, status).await?;

	let after = services.profile.displayname(user_id).await.ok();
	let expected = if editable {
		PAGE_DISPLAYNAME
	} else {
		SMUGGLED_DISPLAYNAME
	};

	if after.as_deref().ne(&Some(expected)) {
		return Err!(
			"{user_id}'s display name was {after:?} after the page, expected {expected:?}"
		);
	}

	Ok(())
}
