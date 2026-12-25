mod notifications;
mod pushers;
mod pushers_ack;
mod pushers_set;
mod pushrules;
mod pushrules_global;
mod pushrules_rule;
mod pushrules_rule_actions;
mod pushrules_rule_enabled;
#[cfg(test)]
mod tests;

use http::StatusCode;
use ruma::{
	api::error::{ErrorKind, UserLimitExceededErrorData},
	push::{AnyPushRuleRef, NewPushRule, RuleKind, Ruleset, SimplePushRule},
};
use tuwunel_core::{
	Err, Error, Result, config::WellKnownConfig, err, utils::json::serialized_len,
};
use tuwunel_service::account_data::{MAX_RULE_BYTES, MAX_RULE_ID_BYTES, admits_rule};

pub(crate) use self::{
	notifications::get_notifications_route,
	pushers::get_pushers_route,
	pushers_ack::ack_pusher_route,
	pushers_set::set_pushers_route,
	pushrules::get_pushrules_all_route,
	pushrules_global::get_pushrules_global_route,
	pushrules_rule::{delete_pushrule_route, get_pushrule_route, set_pushrule_route},
	pushrules_rule_actions::{get_pushrule_actions_route, set_pushrule_actions_route},
	pushrules_rule_enabled::{get_pushrule_enabled_route, set_pushrule_enabled_route},
};

fn check_rule_admission(
	ruleset: &Ruleset,
	rule: &NewPushRule,
	well_known: &WellKnownConfig,
) -> Result {
	let rule_id = rule.rule_id();

	if rule_id.len() > MAX_RULE_ID_BYTES {
		return Err!(Request(TooLarge("Push rule ID is too long.")));
	}

	if !admits_rule(ruleset, rule.kind(), rule_id) {
		return Err(too_many_rules(well_known));
	}

	Ok(())
}

/// The refusal of a rule past the account's limit.
///
/// `M_USER_LIMIT_EXCEEDED` requires an address where the user learns more. It
/// is the operator's, and without one configured the code is `M_INVALID_PARAM`.
fn too_many_rules(well_known: &WellKnownConfig) -> Error {
	let message = "Account has too many push rules.";

	well_known
		.support_uri()
		.map(UserLimitExceededErrorData::new)
		.map(ErrorKind::UserLimitExceeded)
		.map(|kind| Error::Request(kind, message.into(), StatusCode::BAD_REQUEST))
		.unwrap_or_else(|| err!(Request(InvalidParam("{message}"))))
}

fn check_rule_size(ruleset: &Ruleset, kind: RuleKind, rule_id: &str) -> Result {
	let rule = ruleset
		.get(kind, rule_id)
		.ok_or_else(|| err!(Request(NotFound("Push rule not found."))))?;

	let size = match rule {
		| AnyPushRuleRef::Override(rule) | AnyPushRuleRef::Underride(rule) =>
			serialized_len(&(&rule.conditions, &rule.actions))?,

		| AnyPushRuleRef::Content(rule) => serialized_len(&(&rule.pattern, &rule.actions))?,

		| AnyPushRuleRef::Room(SimplePushRule { actions, .. })
		| AnyPushRuleRef::Sender(SimplePushRule { actions, .. }) => serialized_len(actions)?,
	};

	if size > MAX_RULE_BYTES {
		return Err!(Request(TooLarge("Push rule is too large.")));
	}

	Ok(())
}
