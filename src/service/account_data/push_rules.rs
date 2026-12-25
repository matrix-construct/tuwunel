//! Push-rule account data helpers.
//!
//! The module edits, seeds and upgrades a user's `m.push_rules` under their update lock, so a rule
//! saved meanwhile is kept, and carries a room's rule to a successor room. Only a user without
//! stored rules is given the server's defaults: rules that cannot be read are refused, not replaced.

use std::borrow::Cow;

use ruma::{
	RoomId, UserId,
	events::{
		GlobalAccountDataEventType, RoomAccountDataEventType,
		push_rules::{PushRulesEvent, PushRulesEventContent},
	},
	push::{
		Action, Actions, AnyPushRuleRef, NewPushRule, NewSimplePushRule, PredefinedContentRuleId,
		PredefinedOverrideRuleId, RuleKind, Ruleset,
	},
};
use tuwunel_core::{Error, Result, debug_warn, err, implement, utils::json::serialized_len};

use super::{MAX_RULE_BYTES, MergedRevision, Revision, Updating, admits_rule};

/// Brings the user's stored push rules up to date, as [`Self::current_push_rules`] reads them.
///
/// Call this before reading the stored event itself. Unreadable rules remain unchanged.
///
/// # Panics
///
/// Panics when dispatching the global sequence number for the changed ruleset fails.
#[implement(super::Service)]
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		%user_id,
	),
)]
pub async fn refresh_push_rules(&self, user_id: &UserId) { self.up_to_date(user_id).await.ok(); }

/// The user's push rules, seeded or upgraded when what is stored calls for it.
///
/// A user without stored rules is given the server's defaults, and rules from before MSC4210 lose
/// the mention rules it deprecates and gain the current defaults. Either is decided again under
/// the user's update lock, so rules written meanwhile are kept.
///
/// # Errors
///
/// Returns a database error, without replacing them, when the stored rules cannot be read. Returns
/// a not-found request error when they are erased while this call runs.
///
/// # Panics
///
/// Panics when dispatching the global sequence number for the changed ruleset fails.
#[implement(super::Service)]
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		%user_id,
	),
)]
pub async fn current_push_rules(&self, user_id: &UserId) -> Result<Ruleset> {
	if let Some(ruleset) = self.up_to_date(user_id).await? {
		return Ok(ruleset);
	}

	self.stored_push_rules(user_id)
		.await?
		.ok_or_else(no_rules)
}

/// Stores the server's default push rules for a user who has none.
///
/// Stored rules are kept as they are, and so are rules that cannot be read. Those are logged and
/// are no error, so that a sign-in never fails over them.
///
/// # Errors
///
/// Returns an error when the defaults cannot be encoded.
///
/// # Panics
///
/// Panics when dispatching the global sequence number for the new ruleset fails.
#[implement(super::Service)]
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		%user_id,
	),
)]
pub async fn seed_push_rules(&self, user_id: &UserId) -> Result {
	self.modify(None, user_id, event_type(), |stored: Result<Option<PushRulesEvent>>| {
		let stored = stored.map_err(|e| unreadable(user_id, &e));

		Ok(matches!(stored, Ok(None)).then(|| seeded(user_id)))
	})
	.await
}

/// The ruleset that a user's events are judged by.
///
/// It is the stored one, unless that still holds a mention rule MSC4210
/// deprecates. Such rules are judged as if they had been upgraded, and what is
/// stored stays: the caller may hold the user's update lock, which an upgrade
/// takes.
pub(crate) fn judged_rules(event: PushRulesEvent, user_id: &UserId) -> Ruleset {
	let event = if holds_retired_rules(&event.content.global) {
		upgraded(event, user_id)
	} else {
		event
	};

	event.content.global
}

/// The stored push rules, if they needed no change.
///
/// Otherwise they are seeded or upgraded under the user's update lock, and a
/// caller that wants them reads them again.
#[implement(super::Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn up_to_date(&self, user_id: &UserId) -> Result<Option<Ruleset>> {
	if let Some(ruleset) = self.stored_push_rules(user_id).await?
		&& !is_outdated(&ruleset)
	{
		return Ok(Some(ruleset));
	}

	self.modify(None, user_id, event_type(), |stored| {
		stored
			.map(|event| refreshed(event, user_id))
			.map_err(|e| unreadable(user_id, &e))
	})
	.await?;

	Ok(None)
}

#[implement(super::Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn stored_push_rules(&self, user_id: &UserId) -> Result<Option<Ruleset>> {
	self.stored_event(None, user_id, &GlobalAccountDataEventType::PushRules.to_cow_str())
		.await
		.map(|event| event.map(|event: PushRulesEvent| event.content.global))
		.map_err(|e| unreadable(user_id, &e))
}

fn refreshed(stored: Option<PushRulesEvent>, user_id: &UserId) -> Option<PushRulesEvent> {
	match stored {
		| None => Some(seeded(user_id)),
		| Some(event) => is_outdated(&event.content.global).then(|| upgraded(event, user_id)),
	}
}

/// Edits the user's push rules under their update lock.
///
/// `edit` changes the stored ruleset in place, or the server's defaults for a user without stored
/// rules, and an error from it is returned without a write. No other write for the user lands
/// between the read and the write, so concurrent edits all land. The mention rules MSC4210
/// deprecates are left in place, since a client that still holds one may switch it off.
///
/// # Errors
///
/// Returns a database error when the stored rules cannot be read, or the error from `edit`.
///
/// # Panics
///
/// Panics when dispatching the global sequence number for the changed ruleset fails.
#[implement(super::Service)]
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		%user_id,
	),
)]
pub async fn modify_push_rules<F>(&self, user_id: &UserId, edit: F) -> Result
where
	F: FnOnce(&mut Ruleset) -> Result + Send,
{
	self.modify(None, user_id, event_type(), |stored| {
		let event = stored
			.map_err(|e| unreadable(user_id, &e))?
			.unwrap_or_else(|| seeded(user_id));

		edited(event, edit).map(Some)
	})
	.await
}

fn edited<F>(mut event: PushRulesEvent, edit: F) -> Result<PushRulesEvent>
where
	F: FnOnce(&mut Ruleset) -> Result,
{
	edit(&mut event.content.global)?;

	Ok(event)
}

fn seeded(user_id: &UserId) -> PushRulesEvent {
	PushRulesEvent {
		content: PushRulesEventContent { global: Ruleset::server_default(user_id) },
	}
}

/// Whether a ruleset was stored before the current server defaults.
///
/// It then still holds a mention rule MSC4210 deprecates, or lacks the default
/// reply rule.
fn is_outdated(ruleset: &Ruleset) -> bool {
	holds_retired_rules(ruleset)
		|| ruleset
			.get(RuleKind::Override, PredefinedOverrideRuleId::Reply)
			.is_none()
}

#[expect(deprecated)]
fn holds_retired_rules(ruleset: &Ruleset) -> bool {
	ruleset
		.get(RuleKind::Override, PredefinedOverrideRuleId::ContainsDisplayName)
		.is_some()
		|| ruleset
			.get(RuleKind::Override, PredefinedOverrideRuleId::RoomNotif)
			.is_some()
		|| ruleset
			.get(RuleKind::Content, PredefinedContentRuleId::ContainsUserName)
			.is_some()
}

/// Brings an event's server-default rules up to date.
///
/// The mention rules MSC4210 deprecates go, while the user's own rules and
/// their choices on the remaining defaults are kept.
#[expect(deprecated)]
fn upgraded(mut event: PushRulesEvent, user_id: &UserId) -> PushRulesEvent {
	let ruleset = &mut event.content.global;

	ruleset
		.remove(RuleKind::Override, PredefinedOverrideRuleId::ContainsDisplayName)
		.ok();

	ruleset
		.remove(RuleKind::Override, PredefinedOverrideRuleId::RoomNotif)
		.ok();

	ruleset
		.remove(RuleKind::Content, PredefinedContentRuleId::ContainsUserName)
		.ok();

	ruleset.update_with_server_default(Ruleset::server_default(user_id));

	event
}

fn no_rules() -> Error { err!(Request(NotFound("PushRules event not found."))) }

fn unreadable(user_id: &UserId, e: &Error) -> Error {
	err!(Database(warn!(
		%user_id,
		error = %e,
		"Invalid push rules account data event in database"
	)))
}

fn event_type() -> RoomAccountDataEventType {
	GlobalAccountDataEventType::PushRules
		.to_cow_str()
		.into()
}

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

	Revision::new(None, user_id, event_type(), Cow::Owned(data)).map(Some)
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
