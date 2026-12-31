use std::borrow::Cow;

use ruma::{UserId, events::GlobalAccountDataEventType, push};
use serde_json::json;
use tuwunel_core::{
	Err, Result, boxed, error, implement, info,
	utils::{BoolExt, string::truncate_chars},
	warn,
};

use crate::{
	membership::Join,
	profile::{MAX_DISPLAYNAME_LENGTH, Propagation},
};

#[derive(Debug, Default)]
pub struct Register<'a> {
	pub user_id: Option<&'a UserId>,
	pub username: Option<&'a str>,
	pub password: Option<&'a str>,
	pub origin: Option<&'a str>,
	pub is_appservice: bool,
	pub is_guest: bool,
	pub grant_first_user_admin: bool,
	pub displayname: Option<&'a str>,
	pub omit_displayname_suffix: bool,
}

/// Fully register a local user
///
/// Returns a device id and access token for the registered user
#[implement(super::Service)]
// cross-crate codegen firewall
#[boxed]
#[tracing::instrument(name = "full_register", level = "info", skip(self, password))]
pub async fn full_register<'a>(
	&'a self,
	Register {
		username,
		user_id,
		password,
		origin,
		is_appservice,
		is_guest,
		grant_first_user_admin,
		displayname,
		omit_displayname_suffix,
	}: Register<'a>,
) -> Result {
	let ref user_id = user_id
		.map(ToOwned::to_owned)
		.map(Ok)
		.or_else(|| {
			username.map(|username| {
				UserId::parse_with_server_name(username, self.services.globals.server_name())
			})
		})
		.transpose()?
		.expect("Caller failed to supply either user_id or username parameter");

	self.require_local(user_id)?;

	// Create user
	self.services
		.users
		.create(user_id, password, origin)
		.await?;

	let displayname =
		self.registration_displayname(user_id, displayname, omit_displayname_suffix);

	self.services
		.profile
		.set_displayname(user_id, Some(&displayname), Some(Propagation::None))
		.await?;

	// Initial account data
	self.services
		.account_data
		.update(
			None,
			user_id,
			GlobalAccountDataEventType::PushRules
				.to_string()
				.into(),
			&serde_json::to_value(ruma::events::push_rules::PushRulesEvent {
				content: ruma::events::push_rules::PushRulesEventContent {
					global: push::Ruleset::server_default(user_id),
				},
			})?,
		)
		.await?;

	if !is_guest
		&& !is_appservice
		&& grant_first_user_admin
		&& self
			.services
			.config
			.registration
			.grant_admin_to_first_user
		&& self
			.services
			.admin
			.make_first_user_admin(user_id)
			.await?
	{
		warn!("Granting {user_id} admin privileges as the first user");
	}

	if is_appservice
		|| (self
			.services
			.config
			.registration
			.guests
			.allow_auto_join_rooms
			.is_false()
			&& is_guest)
	{
		return Ok(());
	}

	for room in &self
		.services
		.server
		.config
		.registration
		.auto_join_rooms
	{
		let Ok(room_id) = self.services.alias.maybe_resolve(room).await else {
			error!(
				"Failed to resolve room alias to room ID when attempting to auto join {room}, \
				 skipping"
			);

			continue;
		};

		if !self.services.state_cache.resident(&room_id).await {
			warn!("Skipping room {room} to automatically join as we have never joined before.");

			continue;
		}

		match self
			.services
			.membership
			.join(Join {
				sender_user: user_id,
				room_id: &room_id,
				orig_room_id: Some(room),
				reason: Some("Automatically joining this room upon registration".to_owned()),
				servers: &[],
				is_appservice: false,
				extra_content: None,
			})
			.await
		{
			| Err(e) => {
				// don't return this error so we don't fail registrations
				error!("Failed to automatically join room {room} for user {user_id}: {e}");
			},
			| _ => {
				info!("Automatically joined room {room} for user {user_id}");
			},
		}
	}

	Ok(())
}

/// Records that a new account accepted every document `registration_terms`
/// names.
///
/// Nothing is stored when it names none.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip(self))]
pub async fn record_accepted_terms(&self, user_id: &UserId) -> Result {
	let accepted: Vec<_> = self
		.services
		.config
		.registration_terms
		.values()
		.flat_map(|policy| policy.translations.values())
		.map(|translation| translation.url.as_str())
		.collect();

	if accepted.is_empty() {
		return Ok(());
	}

	let event_type = "m.accepted_terms";
	let event = json!({
		"type": event_type,
		"content": { "accepted": accepted },
	});

	self.services
		.account_data
		.update(None, user_id, event_type.into(), &event)
		.await
}

/// Refuses a user ID on another server as an invalid username.
///
/// Registration routes check this before they look up the name or consume a
/// registration token, and [`Self::full_register`] checks it for every caller.
#[implement(super::Service)]
pub fn require_local(&self, user_id: &UserId) -> Result {
	if !self.services.globals.user_is_local(user_id) {
		return Err!(Request(InvalidUsername("Username names another server.")));
	}

	Ok(())
}

/// The display name an account registers with.
///
/// The given name, or else the localpart, is shortened to the length limit,
/// and `registration.displayname_suffix` follows it unless omitted, empty or
/// too long to fit.
#[implement(super::Service)]
#[must_use]
pub fn registration_displayname<'a>(
	&self,
	user_id: &'a UserId,
	displayname: Option<&'a str>,
	omit_suffix: bool,
) -> Cow<'a, str> {
	let suffix = self
		.services
		.config
		.registration
		.displayname_suffix
		.as_str();

	let suffix = omit_suffix
		.or_some(suffix)
		.filter(|suffix| !suffix.is_empty());

	new_displayname(displayname.unwrap_or_else(|| user_id.localpart()), suffix)
}

// The account already exists here, so an overlong name is shortened rather than refused.
fn new_displayname<'a>(name: &'a str, suffix: Option<&str>) -> Cow<'a, str> {
	let name = truncate_chars(name, MAX_DISPLAYNAME_LENGTH);
	let fits = |suffix: &&str| {
		name.chars()
			.count()
			.saturating_add(suffix.chars().count())
			.lt(&MAX_DISPLAYNAME_LENGTH)
	};

	suffix
		.filter(fits)
		.map_or_else(|| name.into(), |suffix| format!("{name} {suffix}").into())
}

#[cfg(test)]
mod tests {
	use super::{MAX_DISPLAYNAME_LENGTH, new_displayname};

	#[test]
	fn a_name_that_fits_is_kept() {
		assert_eq!(new_displayname("june", None), "june");
		assert_eq!(new_displayname("june", Some("💕")), "june 💕");
	}

	#[test]
	fn an_overlong_name_is_shortened_to_the_limit() {
		let long = "é".repeat(MAX_DISPLAYNAME_LENGTH + 1);

		assert_eq!(new_displayname(&long, None).chars().count(), MAX_DISPLAYNAME_LENGTH);
		assert_eq!(new_displayname(&long, Some("💕")).chars().count(), MAX_DISPLAYNAME_LENGTH);
	}

	#[test]
	fn the_suffix_is_added_only_where_it_fits() {
		let fits = "n".repeat(MAX_DISPLAYNAME_LENGTH - 2);
		let full = "n".repeat(MAX_DISPLAYNAME_LENGTH - 1);

		assert_eq!(new_displayname(&fits, Some("💕")), format!("{fits} 💕"));
		assert_eq!(new_displayname(&full, Some("💕")), full);
	}

	#[test]
	fn an_overlong_suffix_leaves_the_name_alone() {
		let suffix = "s".repeat(MAX_DISPLAYNAME_LENGTH);

		assert_eq!(new_displayname("june", Some(&suffix)), "june");
	}
}
