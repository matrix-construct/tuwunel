//! Room push-rule migration helpers.
//!
//! The module carries a room-specific push rule to a successor room while preserving user choices.
//! Shared account-data limits are enforced before the replacement ruleset is stored.

use std::borrow::Cow;

use ruma::{
	RoomId, UserId,
	events::{GlobalAccountDataEventType, push_rules::PushRulesEvent},
	push::{Action, Actions, AnyPushRuleRef, NewPushRule, NewSimplePushRule, RuleKind},
};
use tuwunel_core::{Result, debug_warn, err, implement, utils::json::serialized_len};

use super::{MAX_RULE_BYTES, MergedRevision, Revision, Updating, admits_rule};

/// Copies a room's push rule to a successor room.
///
/// The source rule's enabled state travels with it, so a rule the user had
/// switched off does not come back on in the successor. A destination rule that
/// already exists keeps its own enabled state and takes only the actions.
///
/// # Panics
///
/// Panics when dispatching the global sequence number for the changed ruleset fails.
#[implement(super::Service)]
pub async fn copy_room_push_rule(
	&self,
	user_id: &UserId,
	from_room: &RoomId,
	to_room: &RoomId,
) -> Result {
	let updating = self.lock(user_id).await;

	if let Some(revision) = self
		.copied_room_push_rule(&updating, user_id, from_room, to_room)
		.await?
	{
		self.write(&updating, revision).await;
	}

	Ok(())
}

/// Builds the ruleset revision copying a room's push rule to a successor room.
///
/// The caller holds the user's update lock, so a rules update cannot land
/// between this read and the revision's commit. Nothing is copied from an
/// unreadable ruleset, a room with no rule, or a ruleset with no room for it.
/// Matching destination actions also suppress the write.
///
/// # Errors
///
/// Returns an error when the copied rule cannot be inserted, its source's
/// disabled state cannot be applied, or the ruleset cannot be encoded.
#[implement(super::Service)]
pub async fn copied_room_push_rule<'a>(
	&self,
	_updating: &Updating,
	user_id: &'a UserId,
	from_room: &RoomId,
	to_room: &RoomId,
) -> MergedRevision<'a> {
	let Ok(event): Result<PushRulesEvent> = self
		.get_global(user_id, GlobalAccountDataEventType::PushRules)
		.await
	else {
		return Ok(None);
	};

	let ruleset = &event.content.global;

	let Some(AnyPushRuleRef::Room(rule)) = ruleset.get(RuleKind::Room, from_room) else {
		return Ok(None);
	};

	if let Some(AnyPushRuleRef::Room(existing)) = ruleset.get(RuleKind::Room, to_room)
		&& same_actions(&existing.actions, &rule.actions)
	{
		return Ok(None);
	}

	if !admits_rule(ruleset, RuleKind::Room, to_room.as_str())
		|| serialized_len(&rule.actions)? > MAX_RULE_BYTES
	{
		debug_warn!(%user_id, %to_room, "Ruleset has no room for the copied push rule");

		return Ok(None);
	}

	let (actions, enabled) = (rule.actions.clone(), rule.enabled);
	let copied = NewPushRule::Room(NewSimplePushRule::new(to_room.to_owned(), actions));
	let event = with_room_rule(event, copied, to_room, enabled)?;
	let data = serde_json::to_value(event)?;
	let event_type = GlobalAccountDataEventType::PushRules
		.to_cow_str()
		.as_ref()
		.into();

	Revision::new(None, user_id, event_type, Cow::Owned(data)).map(Some)
}

fn same_actions(left: &Actions, right: &Actions) -> bool {
	// Compared as JSON: ruma's `Action` has no `PartialEq`.
	let same = |(left, right): (&Action, &Action)| {
		serde_json::to_value(left)
			.ok()
			.eq(&serde_json::to_value(right).ok())
	};

	left.len() == right.len() && left.iter().zip(right.iter()).all(same)
}

/// Inserts a copied room rule into a ruleset event.
///
/// A new destination rule inherits the source rule's enabled state. An
/// existing destination rule keeps its own.
fn with_room_rule(
	mut event: PushRulesEvent,
	rule: NewPushRule,
	to_room: &RoomId,
	enabled: bool,
) -> Result<PushRulesEvent> {
	let ruleset = &mut event.content.global;
	let disable = !enabled && ruleset.get(RuleKind::Room, to_room).is_none();

	ruleset
		.insert(rule, None, None)
		.map_err(|e| err!(Request(InvalidParam("Failed to copy room push rule: {e}"))))?;

	if disable {
		ruleset
			.set_enabled(RuleKind::Room, to_room, false)
			.map_err(|e| err!(Request(InvalidParam("Failed to copy push rule state: {e}"))))?;
	}

	Ok(event)
}
