use std::future::ready;

use axum::extract::State;
use futures::FutureExt;
#[expect(deprecated)]
use ruma::api::client::discovery::get_capabilities::v3::{
	SetAvatarUrlCapability, SetDisplayNameCapability,
};
use ruma::{
	UInt,
	api::client::discovery::get_capabilities::v3::{
		AccountModerationCapability, Capabilities, ChangePasswordCapability,
		DelayedEventsCapability, ForgetForcedUponLeaveCapability, GetLoginTokenCapability,
		ProfileFieldsCapability, Request, Response, RoomVersionsCapability,
		ThirdPartyIdChangesCapability, WebPushCapability,
	},
	profile::ProfileFieldName,
};
use serde_json::json;
use tokio::sync::OnceCell;
use tuwunel_core::{Result, utils::BoolExt};
use tuwunel_service::{Services, delayed_events::Limits};

use crate::{
	RumaInline,
	profile::is_limited_guest,
	utils::{can_reauthenticate, may_get_login_token},
};

/// The capabilities that depend on the user who asks.
///
/// The rest follow from the configuration alone.
struct UserCapabilities {
	set_displayname: bool,
	set_avatar_url: bool,
	profile_fields: ProfileFieldsCapability,
	thirdparty_id_changes: ThirdPartyIdChangesCapability,
	get_login_token: GetLoginTokenCapability,
	change_password: ChangePasswordCapability,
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
	let sender_user = body.sender_user();

	// MSC4323: advertise admin moderation only to admins; absence implies
	// neither suspend nor lock is available to the caller.
	let account_moderation = services.admin.user_is_admin(sender_user).await;

	let appservice = body.appservice_info.is_some();
	let may_set = async |field| {
		services
			.profile
			.may_set_field(&field, appservice, || ready(account_moderation))
			.await
	};

	// MSC3823: refused to administrators and bridged users as well.
	let suspended = services.users.is_suspended(sender_user).await;
	let limited = suspended || is_limited_guest(&services, &body).await;
	let set_displayname = !suspended && may_set(ProfileFieldName::DisplayName).await;
	let set_avatar_url = !limited && may_set(ProfileFieldName::AvatarUrl).await;
	let profile_fields = profile_fields(set_displayname, set_avatar_url, limited);

	let thirdparty_id_changes = ThirdPartyIdChangesCapability {
		enabled: !suspended && services.sendmail.is_enabled(),
	};

	// Both answers below cost at most one look at the user's stages.
	let sender_device = body.sender_device.as_deref();
	let answer = OnceCell::new();
	let can_reauthenticate = || {
		answer
			.get_or_init(|| can_reauthenticate(&services, sender_user, sender_device))
			.map(|&can| can)
	};

	let enabled = may_get_login_token(&services, sender_user, can_reauthenticate()).await;
	let get_login_token = GetLoginTokenCapability { enabled };

	// The endpoint serves no appservice acting as a user.
	let enabled = !appservice
		&& services
			.users
			.may_change_password(sender_user)
			.await
		&& can_reauthenticate().await;

	let change_password = ChangePasswordCapability { enabled };

	let user = UserCapabilities {
		set_displayname,
		set_avatar_url,
		profile_fields,
		thirdparty_id_changes,
		get_login_token,
		change_password,
		account_moderation,
	};

	capabilities(&services, user).map(Response::new)
}

/// The profile field policy, which Matrix 1.16 clients read in place of the
/// two older capabilities.
///
/// A suspended account can change no field, and a limited guest its display
/// name alone. Where that is closed too, the capability is off. Anyone else is
/// told the fields the server's options close.
fn profile_fields(
	set_displayname: bool,
	set_avatar_url: bool,
	limited: bool,
) -> ProfileFieldsCapability {
	let displayname = ProfileFieldName::DisplayName;
	let avatar_url = ProfileFieldName::AvatarUrl;

	if limited {
		return ProfileFieldsCapability {
			allowed: set_displayname.then(|| vec![displayname]),
			..ProfileFieldsCapability::new(set_displayname)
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
		thirdparty_id_changes,
		get_login_token,
		change_password,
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

	capabilities.thirdparty_id_changes = thirdparty_id_changes;

	capabilities.get_login_token = get_login_token;

	capabilities.profile_fields = profile_fields.into();

	capabilities.change_password = change_password;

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

	// MSC4140: current clients skip a delayed leave without one of the two names.
	// While disabled the unstable one is absent, since Trixnity takes its presence
	// for support whatever the limits.
	let limits = services.delayed_events.limits();
	let capability =
		|limits| delayed_events_capability(DelayedEventsCapability::default(), limits);

	capabilities.delayed_events = Some(capability(limits.unwrap_or_default()));
	capabilities.unstable_delayed_events = limits.map(capability);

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
		assert_eq!(policy(true).disallowed, None);
		assert!(policy(true).enabled);
		assert!(!policy(false).enabled);
		assert_eq!(policy(false).allowed, None);
		assert_eq!(policy(false).disallowed, None);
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
