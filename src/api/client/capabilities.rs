use std::future::ready;

use axum::extract::State;
#[expect(deprecated)]
use ruma::api::client::discovery::get_capabilities::v3::{
	SetAvatarUrlCapability, SetDisplayNameCapability,
};
use ruma::{
	UInt,
	api::client::{
		discovery::get_capabilities::v3::{
			AccountModerationCapability, Capabilities, ChangePasswordCapability,
			DelayedEventsCapability, ForgetForcedUponLeaveCapability, GetLoginTokenCapability,
			ProfileFieldsCapability, Request, Response, RoomVersionsCapability,
			ThirdPartyIdChangesCapability, WebPushCapability,
		},
		uiaa::AuthType,
	},
	profile::ProfileFieldName,
};
use serde_json::json;
use tuwunel_core::{Result, utils::BoolExt};
use tuwunel_service::{Services, delayed_events::Limits};

use crate::{RumaInline, profile::is_limited_guest, router::uiaa_stages};

/// The capabilities that depend on the user who asks.
///
/// The rest follow from the configuration alone.
struct UserCapabilities {
	set_displayname: bool,
	set_avatar_url: bool,
	profile_fields: ProfileFieldsCapability,
	get_login_token: GetLoginTokenCapability,
	account_moderation: bool,
}

/// # `GET /_matrix/client/v3/capabilities`
///
/// Get information on the supported feature set and other relevant capabilities
/// of this server.
pub(crate) async fn get_capabilities_route(
	State(services): State<crate::State>,
	body: RumaInline<Request>,
) -> Result<Response> {
	// MSC4323: advertise admin moderation only to admins; absence implies
	// neither suspend nor lock is available to the caller.
	let account_moderation = services
		.admin
		.user_is_admin(body.sender_user())
		.await;

	let appservice = body.appservice_info.is_some();
	let may_set = async |field| {
		services
			.profile
			.may_set_field(&field, appservice, || ready(account_moderation))
			.await
	};

	let limited_guest = is_limited_guest(&services, &body).await;
	let set_displayname = may_set(ProfileFieldName::DisplayName).await;
	let set_avatar_url = !limited_guest && may_set(ProfileFieldName::AvatarUrl).await;
	let profile_fields = profile_fields(set_displayname, set_avatar_url, limited_guest);

	let get_login_token = GetLoginTokenCapability {
		enabled: may_get_login_token(&services, &body).await,
	};

	let user = UserCapabilities {
		set_displayname,
		set_avatar_url,
		profile_fields,
		get_login_token,
		account_moderation,
	};

	capabilities(&services, user).map(Response::new)
}

/// Whether `POST /login/get_token` can answer this user with a token.
///
/// Both settings must allow it, and the user must have a way to authenticate
/// again. Without a device, as an appservice may act, only a JWT serves, since
/// the other stages keep a session for the device. The settings come first, so
/// a server without them reads nothing.
#[tracing::instrument(level = "debug", skip_all)]
async fn may_get_login_token(services: &Services, body: &RumaInline<Request>) -> bool {
	let login = &services.config.authentication.login;
	let sender_user = body.sender_user();

	login.via_existing_session
		&& login.via_token
		&& services.users.is_active_local(sender_user).await
		&& uiaa_stages(services, Some(sender_user), body.sender_device.as_deref())
			.await
			.0
			.any(|stage| body.sender_device.is_some() || stage == AuthType::Jwt)
}

/// The profile field policy, which Matrix 1.16 clients read in place of the
/// two older capabilities.
///
/// A limited guest is told that it may change its display name alone, or no
/// field while the server's option closes that one too. Anyone else is told the
/// fields those options close.
fn profile_fields(
	set_displayname: bool,
	set_avatar_url: bool,
	limited_guest: bool,
) -> ProfileFieldsCapability {
	let displayname = ProfileFieldName::DisplayName;
	let avatar_url = ProfileFieldName::AvatarUrl;

	if limited_guest {
		let allowed = set_displayname
			.then_some(displayname)
			.into_iter()
			.collect();

		return ProfileFieldsCapability {
			allowed: Some(allowed),
			..ProfileFieldsCapability::new(true)
		};
	}

	let disallowed: Vec<_> = [(set_displayname, displayname), (set_avatar_url, avatar_url)]
		.into_iter()
		.filter_map(|(allowed, field)| allowed.is_false().then_some(field))
		.collect();

	let disallowed = disallowed
		.is_empty()
		.is_false()
		.then_some(disallowed);

	ProfileFieldsCapability {
		disallowed,
		..ProfileFieldsCapability::new(true)
	}
}

#[expect(deprecated)]
fn capabilities(
	services: &Services,
	UserCapabilities {
		set_displayname,
		set_avatar_url,
		profile_fields,
		get_login_token,
		account_moderation,
	}: UserCapabilities,
) -> Result<Capabilities> {
	let available = services
		.config
		.supported_room_versions()
		.collect();

	let default = services
		.server
		.config
		.rooms
		.default_version
		.clone();

	let mut capabilities = Capabilities::default(); // non_exhaustive: no struct literal

	capabilities.room_versions = RoomVersionsCapability { available, default };

	// MSC3283: deprecated displayname/avatar capabilities for pre-1.16 clients.
	capabilities.set_displayname = SetDisplayNameCapability::new(set_displayname);
	capabilities.set_avatar_url = SetAvatarUrlCapability::new(set_avatar_url);

	// 3PID add/remove is available only when the email subsystem can send.
	capabilities.thirdparty_id_changes =
		ThirdPartyIdChangesCapability { enabled: services.sendmail.is_enabled() };

	capabilities.get_login_token = get_login_token;

	capabilities.profile_fields = profile_fields.into();

	let enabled = services
		.server
		.config
		.authentication
		.login
		.with_password;

	capabilities.change_password = ChangePasswordCapability { enabled };

	capabilities.forget_forced_upon_leave =
		ForgetForcedUponLeaveCapability::new(services.config.rooms.forget_forced_upon_leave);

	capabilities.set(
		"org.matrix.msc4267.forget_forced_upon_leave",
		json!({"enabled": services.config.rooms.forget_forced_upon_leave}),
	)?;

	// MSC4452: stable and unstable names share the media service gate.
	set_preview_url(&mut capabilities, services.media.url_preview_enabled())?;

	// MSC3664: absent rather than present-and-disabled, since a client testing
	// for the key rather than its value would otherwise read support.
	if services.config.push.msc3664_related_event_match {
		capabilities.set("im.nheko.msc3664.related_event_match", json!({"enabled": true}))?;
	}

	if account_moderation {
		capabilities.account_moderation = AccountModerationCapability::new(true, true);
	}

	// MSC4140: absent while disabled; current clients skip a delayed leave
	// without one of the two names.
	let delayed_events = services
		.delayed_events
		.limits()
		.map(|limits| delayed_events_capability(DelayedEventsCapability::default(), limits));

	capabilities.delayed_events = delayed_events;
	capabilities.unstable_delayed_events = delayed_events;

	// MSC4174: absent while Web Push is off; the stable name waits for the merge.
	capabilities.unstable_webpush = services
		.pusher
		.vapid_public_key()
		.map(|vapid| WebPushCapability { enabled: true, vapid: vapid.to_owned() });

	Ok(capabilities)
}

fn set_preview_url(capabilities: &mut Capabilities, enabled: bool) -> Result {
	let value = json!({"enabled": enabled});

	capabilities.set("m.preview_url", value.clone())?;
	capabilities.set("io.element.msc4452.preview_url", value)?;
	Ok(())
}

// non_exhaustive: no struct literal, so the limits fill a default in place
fn delayed_events_capability(
	mut capability: DelayedEventsCapability,
	limits: Limits,
) -> DelayedEventsCapability {
	capability.max_delay_ms = Some(UInt::new_saturating(limits.max_delay_ms));
	capability.max_scheduled = u64::try_from(limits.max_scheduled)
		.ok()
		.map(UInt::new_saturating);

	capability
}

#[cfg(test)]
mod tests {
	use serde_json::to_value;

	use super::{Capabilities, ProfileFieldName, json, profile_fields, set_preview_url};

	#[test]
	fn a_limited_guest_is_told_what_it_may_change() {
		let policy = |set_displayname| profile_fields(set_displayname, false, true);

		assert_eq!(policy(true).allowed, Some(vec![ProfileFieldName::DisplayName]));
		assert_eq!(policy(false).allowed, Some(Vec::new()));
		assert_eq!(policy(true).disallowed, None);
	}

	#[test]
	fn preview_url_capability_names_agree() {
		for enabled in [false, true] {
			let mut capabilities = Capabilities::default();

			set_preview_url(&mut capabilities, enabled).expect("custom capabilities");
			let stable = capabilities
				.get("m.preview_url")
				.expect("stable capability");

			assert_eq!(stable.as_ref(), &json!({"enabled": enabled}));
			assert_eq!(capabilities.get("io.element.msc4452.preview_url"), Some(stable));
			let wire = to_value(&capabilities).expect("capabilities serialize");

			assert_eq!(wire["m.preview_url"], json!({"enabled": enabled}));
		}
	}
}
