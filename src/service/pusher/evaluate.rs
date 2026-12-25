//! Push rule evaluation: which of a user's rules an event meets.
//!
//! Stored rules are read without the mention rules MSC4210 deprecates, and the
//! user's display name only when one of their rules asks for it.

use std::sync::Arc;

use futures::TryFutureExt;
use ruma::{
	RoomId, UInt, UserId,
	events::{
		AnySyncTimelineEvent, GlobalAccountDataEventType, push_rules::PushRulesEvent,
		room::power_levels::RoomPowerLevels,
	},
	push::{Action, PushCondition, PushConditionPowerLevelsCtx, PushConditionRoomCtx, Ruleset},
	serde::Raw,
};
use tracing::Level;
use tuwunel_core::{
	implement,
	utils::{BoolExt, future::OptionFutureExt, result::ErrLog},
};

use super::RelatedEvents;
use crate::account_data::judged_rules;

/// The inputs for evaluating one user's push rules against one event.
///
/// The actions returned borrow from the ruleset alone, so its lifetime stands
/// apart from that of the other inputs.
pub struct Evaluate<'a, 'b> {
	/// The user whose rules are evaluated, and who is notified.
	pub user: &'b UserId,

	/// The user's ruleset, which outlives the borrowed actions returned.
	pub ruleset: &'a Ruleset,

	/// The room's power levels, without which some conditions never match.
	pub power_levels: Option<&'b RoomPowerLevels>,

	/// The event being evaluated, in the format the conditions flatten.
	pub pdu: &'b Raw<AnySyncTimelineEvent>,

	/// The room the event was sent to.
	pub room_id: &'b RoomId,

	/// The joined member count the room member count conditions compare.
	pub room_joined_count: UInt,

	/// The events it relates to, or `None` where they are not resolved at all.
	pub related_events: Option<&'b Arc<RelatedEvents>>,
}

/// The push ruleset a user's notifications are evaluated against.
///
/// A user without stored rules gets the server default ruleset, and stored
/// rules that still hold a mention rule MSC4210 deprecates are read without
/// it.
#[implement(super::Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub async fn ruleset(&self, user_id: &UserId) -> Ruleset {
	self.services
		.account_data
		.get_global(user_id, GlobalAccountDataEventType::PushRules)
		.map_ok(|event: PushRulesEvent| judged_rules(event, user_id))
		.await
		.log_err(Level::TRACE)
		.unwrap_or_else(|_| Ruleset::server_default(user_id))
}

/// The actions of the user's first push rule that applies to the event.
///
/// None apply to an event of the user's own. The user's display name is looked
/// up only when one of their rules asks for it, and the actions live as long as
/// the ruleset.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub async fn get_actions<'a>(
	&self,
	Evaluate {
		user,
		ruleset,
		power_levels,
		pdu,
		room_id,
		related_events,
		room_joined_count,
	}: Evaluate<'a, '_>,
) -> &'a [Action] {
	let user_display_name = reads_display_name(ruleset)
		.then_async(|| self.display_name_in(room_id, user))
		.unwrap_or_default()
		.await;

	let power_levels = power_levels.map(|power_levels| PushConditionPowerLevelsCtx {
		users: power_levels.users.clone(),
		users_default: power_levels.users_default,
		notifications: power_levels.notifications.clone(),
		rules: power_levels.rules.clone(),
	});

	let ctx = PushConditionRoomCtx::new(
		room_id.to_owned(),
		room_joined_count,
		user.to_owned(),
		user_display_name,
	);

	let ctx = related_events
		.cloned()
		.into_iter()
		.fold(ctx, PushConditionRoomCtx::with_related_events);

	let ctx = power_levels
		.into_iter()
		.fold(ctx, PushConditionRoomCtx::with_power_levels);

	ruleset.get_actions(pdu, &ctx).await
}

/// Whether an enabled rule asks for the user's display name.
///
/// None of the server's defaults does, so for most users nothing is read.
#[expect(deprecated)]
fn reads_display_name(ruleset: &Ruleset) -> bool {
	ruleset
		.override_
		.iter()
		.chain(&ruleset.underride)
		.filter(|rule| rule.enabled)
		.flat_map(|rule| &rule.conditions)
		.any(|condition| matches!(condition, PushCondition::ContainsDisplayName))
}

/// The user's display name in the room, empty when they have none there.
///
/// Without a member event to read, as for an invite to a room this server is
/// not in, it is the name of their profile or else their localpart.
#[implement(super::Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn display_name_in(&self, room_id: &RoomId, user: &UserId) -> String {
	self.services
		.state_accessor
		.get_member(room_id, user)
		.map_ok(|member| member.displayname.unwrap_or_default())
		.or_else(|_| self.services.profile.displayname(user))
		.unwrap_or_else(|_| user.localpart().to_owned())
		.await
}
