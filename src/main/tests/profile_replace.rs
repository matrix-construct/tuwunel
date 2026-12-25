#![cfg(test)]

//! MSC4437 whole-profile replace on a booted server.
//!
//! A replace stores exactly the profile it is given, deleting every field it
//! omits. A member event goes to each room only when the display name or avatar
//! changes.
//!
//! An invalid profile is refused whole, and the stable and unstable paths
//! answer alike.

use futures::{Stream, StreamExt};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use tuwunel_core::{
	Result,
	ruma::{OwnedUserId, RoomId, UserId, profile::ProfileFieldName},
};
use tuwunel_service::{
	Services,
	profile::{ProfileChange, Propagation, string_field},
	users::{NewDevice, PASSWORD_SENTINEL, Register},
};

use self::{
	answered::answered,
	client::{Client, accepted, field, register},
	fixture::boot,
	refused::refused,
	require::require,
};

mod client;
mod fixture;

#[path = "client/answered.rs"]
mod answered;

#[path = "client/get.rs"]
mod get;

#[path = "client/member_events.rs"]
mod member_events;

#[path = "client/put.rs"]
mod put;

#[path = "client/query.rs"]
mod query;

#[path = "client/refused.rs"]
mod refused;

#[path = "client/require.rs"]
mod require;

#[path = "client/state.rs"]
mod state;

const OWNER_TOKEN: &str = "profile-replace-owner-access-token";
const OTHER_TOKEN: &str = "profile-replace-other-access-token";
const SSO_TOKEN: &str = "profile-replace-single-sign-on-token";
const CUSTOM: &str = "com.example.x";
const OPTIONS: [&str; 4] = [
	"logging.enable=false",
	"registration.enable=true",
	r#"registration.token="profile-replace-registration-token""#,
	"registration.guests.enable=true",
];

#[test]
fn replace_overwrites_the_whole_profile() -> Result { boot("profile-replace", OPTIONS, exercise) }

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	let owner_id = register(services, "replaceowner", OWNER_TOKEN).await?;
	let owner = Client { services, base, token: OWNER_TOKEN };
	let room = owner
		.create_room(&json!({ "preset": "public_chat" }))
		.await?;

	set_up(services, &owner, &owner_id, &room).await?;
	replaces(&owner, &owner_id, &room).await?;
	restates(services, &owner, &owner_id, &room).await?;
	refuses_invalid(&owner, &owner_id, &room).await?;
	answers_unstable(&owner, &owner_id).await?;
	refuses_others(services, base, &owner_id).await?;
	limits_guests(services, base).await?;
	clears(&owner, &owner_id, &room).await?;
	advertises(&owner).await
}

async fn set_up(
	services: &Services,
	owner: &Client<'_>,
	owner_id: &UserId,
	room: &RoomId,
) -> Result {
	let fields = [
		string_field(ProfileFieldName::DisplayName, Some("Before")),
		string_field(ProfileFieldName::AvatarUrl, Some("mxc://localhost/before")),
		("com.example.keep".into(), Some(json!(1))),
		("com.example.drop".into(), Some(json!("x"))),
	];

	services
		.profile
		.set_profile_keys(owner_id, &fields, Some(Propagation::All))
		.await?;

	nick(owner, owner_id, room, "Nick").await
}

/// A replace deletes what it omits and overrides the room's nick, in one
/// member event.
///
/// The avatar it deletes leaves the room's member event too. The kept field's
/// float is valid JSON but not canonical JSON, which a replace still takes.
async fn replaces(owner: &Client<'_>, owner_id: &UserId, room: &RoomId) -> Result {
	let before = owner.member_events(room).await?;
	let body = json!({ "displayname": "After", "com.example.keep": 2.5 });
	let (stored, after) = replace(owner, owner_id, room, &body).await?;

	assert_eq!(stored, body, "the replace stored another profile");
	assert_eq!(after, before.saturating_add(1), "the replace sent {after} member events");

	let member = owner.get(&member_path(room, owner_id)).await?;

	assert_eq!(member["displayname"], "After", "the room kept {member}");
	require(member.get("avatar_url").is_none(), "the room kept the deleted avatar")
}

/// Replace the owner's profile and read back what it stores and how many
/// member events the room holds.
///
/// The replace must answer with an empty JSON object.
#[tracing::instrument(level = "debug", skip_all)]
async fn replace(
	owner: &Client<'_>,
	owner_id: &UserId,
	room: &RoomId,
	body: &Value,
) -> Result<(Value, usize)> {
	let reply = owner.put(&profile_path(owner_id), body).await?;

	assert_eq!(reply, json!({}), "the replace answered other than an empty object");

	read_back(owner, owner_id, room).await
}

async fn read_back(
	owner: &Client<'_>,
	owner_id: &UserId,
	room: &RoomId,
) -> Result<(Value, usize)> {
	let stored = owner.get(&profile_path(owner_id)).await?;
	let members = owner.member_events(room).await?;

	Ok((stored, members))
}

/// A replace restating the display name keeps the room's nick and sends no
/// member event.
///
/// The restated name is still logged for the owner's own devices, while the
/// room's log names only the field that changed.
async fn restates(
	services: &Services,
	owner: &Client<'_>,
	owner_id: &UserId,
	room: &RoomId,
) -> Result {
	nick(owner, owner_id, room, "Nick2").await?;

	let before = owner.member_events(room).await?;
	let since = services.globals.current_count();
	let body = json!({ "displayname": "After", "com.example.keep": 3 });
	let (stored, after) = replace(owner, owner_id, room, &body).await?;
	let member = owner.get(&member_path(room, owner_id)).await?;

	assert_eq!(stored, body, "the restate stored another profile");
	assert_eq!(after, before, "the restate sent a member event");
	assert_eq!(member["displayname"], "Nick2", "the restate overwrote the room's nick");

	let profile = &services.profile;
	let owned = logged(profile.profile_changed(owner_id, since, None)).await;
	let shared = logged(profile.room_profile_changed(room, since, None)).await;

	assert_eq!(owned, ["com.example.keep", "displayname"], "the owner's log");
	assert_eq!(shared, ["com.example.keep"], "the room's log");

	Ok(())
}

/// Each invalid profile answers the single-field write's errcode and changes
/// nothing, and so does a request with no body at all.
///
/// Most also ask for a new display name, so a member event sent before the
/// refusal would show.
async fn refuses_invalid(owner: &Client<'_>, owner_id: &UserId, room: &RoomId) -> Result {
	let long_key = format!("com.example.{}", "k".repeat(244));
	let large = "x".repeat(65_536);
	let cases = [
		(json!({ "displayname": "Bad", "Bad.Key": 1 }), "M_INVALID_PARAM"),
		(json!({ "displayname": "Bad", long_key: 1 }), "M_KEY_TOO_LARGE"),
		(
			json!({ "displayname": "Bad", "com.example.large": large }),
			"M_PROFILE_TOO_LARGE",
		),
		(json!({ "displayname": 5 }), "M_BAD_JSON"),
		(json!({ "displayname": null }), "M_BAD_JSON"),
	];

	let url = owner.url(&profile_path(owner_id));
	let before = read_back(owner, owner_id, room).await?;

	for (body, errcode) in cases {
		put_refused(owner, &url, &body, StatusCode::BAD_REQUEST, errcode).await?;
		assert_unchanged(owner, owner_id, room, &before, errcode).await?;
	}

	let bodiless = owner
		.services
		.client
		.clients
		.default
		.put(&url)
		.bearer_auth(owner.token)
		.send()
		.await?;

	refused(bodiless, StatusCode::BAD_REQUEST, "M_NOT_JSON").await?;

	for method in [Method::PUT, Method::DELETE] {
		let url = format!("{url}/Bad.Key");
		let reply = owner
			.request(method, &url, &json!({ "Bad.Key": 1 }))
			.await?;

		refused(reply, StatusCode::BAD_REQUEST, "M_INVALID_PARAM").await?;
	}

	assert_unchanged(owner, owner_id, room, &before, "an absent body").await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn put_refused(
	client: &Client<'_>,
	url: &str,
	body: &Value,
	status: StatusCode,
	errcode: &str,
) -> Result {
	let reply = client.request(Method::PUT, url, body).await?;

	refused(reply, status, errcode).await?;

	Ok(())
}

async fn assert_unchanged(
	owner: &Client<'_>,
	owner_id: &UserId,
	room: &RoomId,
	(profile, members): &(Value, usize),
	cause: &str,
) -> Result {
	let (stored, after) = read_back(owner, owner_id, room).await?;

	assert_eq!(&stored, profile, "{cause} changed the profile");
	assert_eq!(after, *members, "{cause} sent a member event");

	Ok(())
}

/// The unstable path replaces as the stable one does.
///
/// Its replace drops the custom field the earlier ones kept.
async fn answers_unstable(owner: &Client<'_>, owner_id: &UserId) -> Result {
	let path = profile_path(owner_id);
	let url = owner.client_url("unstable/com.beeper.msc4437/", &path);
	let body = json!({ "displayname": "After" });
	let reply = owner.request(Method::PUT, &url, &body).await?;

	accepted(reply).await?;

	let stored = owner.get(&path).await?;

	assert_eq!(stored, body, "the unstable replace stored another profile");

	Ok(())
}

/// Another user may not replace the owner's profile, and a guest may not
/// replace even its own.
///
/// The guest's refusal names guest access, not a missing permission.
async fn refuses_others(services: &Services, base: &str, owner_id: &UserId) -> Result {
	let body = json!({ "displayname": "Other" });

	register(services, "replaceother", OTHER_TOKEN).await?;

	let other = Client { services, base, token: OTHER_TOKEN };
	let url = other.url(&profile_path(owner_id));

	put_refused(&other, &url, &body, StatusCode::FORBIDDEN, "M_FORBIDDEN").await?;

	let (guest_id, guest_token) = register_guest(services, base).await?;
	let guest = Client { services, base, token: &guest_token };
	let url = guest.url(&profile_path(&guest_id));

	put_refused(&guest, &url, &body, StatusCode::FORBIDDEN, "M_GUEST_ACCESS_FORBIDDEN").await
}

/// A guest may change its display name and no other field, and its
/// capabilities say so.
///
/// A single sign-on account has no password either, but its marker is another
/// one, so it keeps every field.
async fn limits_guests(services: &Services, base: &str) -> Result {
	let (guest_id, guest_token) = register_guest(services, base).await?;
	let guest = Client { services, base, token: &guest_token };

	changes_field(&guest, &guest_id, "displayname", StatusCode::OK).await?;
	changes_field(&guest, &guest_id, "avatar_url", StatusCode::FORBIDDEN).await?;
	changes_field(&guest, &guest_id, CUSTOM, StatusCode::FORBIDDEN).await?;

	let capabilities = guest.get("capabilities").await?;
	let capabilities = &capabilities["capabilities"];

	assert_eq!(
		capabilities["m.profile_fields"],
		json!({ "enabled": true, "allowed": ["displayname"] })
	);

	assert_eq!(capabilities["m.set_displayname"]["enabled"], true, "{capabilities}");
	assert_eq!(capabilities["m.set_avatar_url"]["enabled"], false, "{capabilities}");

	let sso_id = UserId::parse_with_server_name("replacesso", guest_id.server_name())?;
	let registration = Register {
		user_id: Some(&sso_id),
		password: Some(PASSWORD_SENTINEL),
		origin: Some("sso"),
		..Default::default()
	};

	let device = NewDevice {
		access_token: Some(SSO_TOKEN),
		..Default::default()
	};

	services.users.full_register(registration).await?;
	services
		.users
		.create_device(&sso_id, device)
		.await?;

	let sso = Client { services, base, token: SSO_TOKEN };
	let capabilities = sso.get("capabilities").await?;

	assert_eq!(
		capabilities["capabilities"]["m.profile_fields"],
		json!({ "enabled": true }),
		"{capabilities}"
	);

	changes_field(&sso, &sso_id, "avatar_url", StatusCode::OK).await?;
	changes_field(&sso, &sso_id, CUSTOM, StatusCode::OK).await
}

async fn changes_field(
	client: &Client<'_>,
	user_id: &UserId,
	name: &str,
	status: StatusCode,
) -> Result {
	let url = client.url(&format!("{}/{name}", profile_path(user_id)));
	let body = json!({ name: "mxc://localhost/guest" });

	for method in [Method::PUT, Method::DELETE] {
		let reply = client.request(method, &url, &body).await?;

		if status == StatusCode::OK {
			answered(reply, status).await?;
		} else {
			refused(reply, status, "M_GUEST_ACCESS_FORBIDDEN").await?;
		}
	}

	Ok(())
}

/// An empty object is a valid profile, so replacing with it clears every
/// field.
///
/// The cleared display name leaves the room's member event too.
async fn clears(owner: &Client<'_>, owner_id: &UserId, room: &RoomId) -> Result {
	let before = owner.member_events(room).await?;
	let (stored, after) = replace(owner, owner_id, room, &json!({})).await?;
	let member = owner.get(&member_path(room, owner_id)).await?;

	assert_eq!(stored, json!({}), "the empty replace left a profile");
	assert_eq!(after, before.saturating_add(1), "the empty replace sent {after} member events");

	require(member.get("displayname").is_none(), "the room kept the cleared name")
}

async fn advertises(owner: &Client<'_>) -> Result {
	let url = owner.client_url("", "versions");
	let reply = owner.get_url(&url).await?;
	let versions = accepted(reply).await?;
	let features = &versions["unstable_features"];

	assert_eq!(features["com.beeper.msc4437"], true, "{features}");
	assert_eq!(features["com.beeper.msc4437.stable"], true, "{features}");

	Ok(())
}

async fn register_guest(services: &Services, base: &str) -> Result<(OwnedUserId, String)> {
	let response = services
		.client
		.clients
		.default
		.post(format!("{base}/_matrix/client/v3/register?kind=guest"))
		.json(&json!({}))
		.send()
		.await?;

	let body = accepted(response).await?;
	let user_id: OwnedUserId = field(&body, "user_id")?.try_into()?;

	require(services.users.is_guest(&user_id).await, "a guest registration made no guest")?;

	let token = field(&body, "access_token")?.to_owned();

	Ok((user_id, token))
}

// Keeps the avatar the room shows, so the override changes the name alone.
async fn nick(owner: &Client<'_>, owner_id: &UserId, room: &RoomId, displayname: &str) -> Result {
	let path = member_path(room, owner_id);
	let current = owner.get(&path).await?;
	let content = json!({
		"membership": "join",
		"displayname": displayname,
		"avatar_url": current["avatar_url"],
	});

	owner
		.put_state(room, "m.room.member", owner_id.as_str(), &content)
		.await?;

	Ok(())
}

async fn logged(changes: impl Stream<Item = ProfileChange<'_>>) -> Vec<String> {
	changes
		.map(|(_, name)| name.to_owned())
		.collect()
		.await
}

fn profile_path(user_id: &UserId) -> String { format!("profile/{user_id}") }

fn member_path(room_id: &RoomId, user_id: &UserId) -> String {
	format!("rooms/{room_id}/state/m.room.member/{user_id}")
}
