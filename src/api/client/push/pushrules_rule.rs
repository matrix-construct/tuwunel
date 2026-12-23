use axum::extract::State;
use ruma::{
	api::client::push::{
		delete_pushrule::{self, v3::Response as DeleteResponse},
		get_pushrule::{self, v3::Response},
		set_pushrule::{self, v3::Response as SetResponse},
	},
	push::{InsertPushRuleError, RemovePushRuleError},
};
use tuwunel_core::{Err, Error, Result, err};

use super::{check_rule_admission, check_rule_size};
use crate::Ruma;

/// # `GET /_matrix/client/r0/pushrules/{scope}/{kind}/{ruleId}`
///
/// Retrieves a single specified push rule for this user.
pub(crate) async fn get_pushrule_route(
	State(services): State<crate::State>,
	body: Ruma<get_pushrule::v3::Request>,
) -> Result<Response> {
	let sender_user = body
		.sender_user
		.as_ref()
		.expect("user is authenticated");

	if super::is_deprecated_mention_rule(body.rule_id.as_str()) {
		return Err!(Request(NotFound("Push rule not found.")));
	}

	let event = super::load_push_rules(&services, sender_user).await?;

	event
		.content
		.global
		.get(body.kind.clone(), &body.rule_id)
		.map(Into::into)
		.map_or_else(
			|| Err!(Request(NotFound("Push rule not found."))),
			|rule| Ok(Response { rule }),
		)
}

/// # `PUT /_matrix/client/r0/pushrules/global/{kind}/{ruleId}`
///
/// Creates a single specified push rule for this user.
pub(crate) async fn set_pushrule_route(
	State(services): State<crate::State>,
	body: Ruma<set_pushrule::v3::Request>,
) -> Result<SetResponse> {
	let sender_user = body.sender_user();
	let (rule, after, before) = (&body.rule, body.after.as_deref(), body.before.as_deref());

	services
		.account_data
		.modify_push_rules(sender_user, |ruleset| {
			check_rule_admission(ruleset, rule)?;

			ruleset
				.insert(rule.clone(), after, before)
				.map_err(|e| insertion_refused(&e))?;

			check_rule_size(ruleset, rule.kind(), rule.rule_id())
		})
		.await?;

	Ok(SetResponse {})
}

fn insertion_refused(error: &InsertPushRuleError) -> Error {
	match error {
		| InsertPushRuleError::ServerDefaultRuleId => err!(Request(InvalidParam(
			"Rule IDs starting with a dot are reserved for server-default rules."
		))),
		| InsertPushRuleError::RelativeToServerDefaultRule => err!(Request(InvalidParam(
			"Can't place a push rule relatively to a server-default rule."
		))),
		| InsertPushRuleError::BeforeHigherThanAfter => err!(Request(InvalidParam(
			"The before rule has a higher priority than the after rule."
		))),
		| InsertPushRuleError::InvalidRuleId =>
			err!(Request(InvalidParam("Rule ID containing invalid characters."))),
		| InsertPushRuleError::UnknownRuleId =>
			err!(Request(NotFound("The before or after rule could not be found."))),
		| _ => err!(Request(InvalidParam("Invalid data."))),
	}
}

/// # `DELETE /_matrix/client/r0/pushrules/global/{kind}/{ruleId}`
///
/// Deletes a single specified push rule for this user.
pub(crate) async fn delete_pushrule_route(
	State(services): State<crate::State>,
	body: Ruma<delete_pushrule::v3::Request>,
) -> Result<DeleteResponse> {
	let sender_user = body.sender_user();

	services
		.account_data
		.modify_push_rules(sender_user, |ruleset| {
			ruleset
				.remove(body.kind.clone(), &body.rule_id)
				.map_err(|e| removal_refused(&e))
		})
		.await?;

	Ok(DeleteResponse {})
}

fn removal_refused(error: &RemovePushRuleError) -> Error {
	match error {
		| RemovePushRuleError::ServerDefault =>
			err!(Request(InvalidParam("Cannot delete a server-default pushrule."))),
		| RemovePushRuleError::NotFound => err!(Request(NotFound("Push rule not found."))),
		| _ => err!(Request(InvalidParam("Invalid data."))),
	}
}
