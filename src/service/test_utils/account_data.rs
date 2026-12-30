//! Account data fixtures: the data a join copies from a room's predecessor.
//!
//! A test gives a user this data in the predecessor, joins the successor, and
//! reads the copies back to see which travelled and in what shape.

use std::{borrow::Cow, sync::Arc};

use futures::TryFutureExt;
use ruma::{
	EventId, OwnedEventId, RoomId, UserId,
	events::{
		GlobalAccountDataEventType, RoomAccountDataEventType, StateEventType,
		push_rules::{PushRulesEvent, PushRulesEventContent},
	},
	push::Ruleset,
};
use serde_json::{Map, Value as JsonValue, json, to_value};
use tuwunel_core::Result;
use tuwunel_matrix::{EventTypeExt, TypeStateKey};

use super::{bob, pdu_json, save_room_state, store_outlier, with_state_key};
use crate::{
	Services,
	account_data::{Revision, Updating},
};

/// The display name mention rule, one of the three MSC4210 retired.
///
/// The server's defaults no longer hold it, so a ruleset with it is an old one.
pub(crate) const RETIRED_RULE: &str = ".m.rule.contains_display_name";

/// Makes `room_id`'s current state a lone create event naming `predecessor`,
/// returning that state's one entry.
///
/// No member event is stored, so a test's transitions are the room's only
/// membership.
pub(crate) async fn successor(
	services: &Services,
	room_id: &RoomId,
	event_id: &EventId,
	predecessor: &RoomId,
) -> Result<(TypeStateKey, OwnedEventId)> {
	let content = json!({
		"room_version": "11",
		"predecessor": { "room_id": predecessor, "event_id": "$tombstone" },
	});

	let pdu = pdu_json(event_id, room_id, bob(), "m.room.create", &content);
	let pdu = with_state_key(pdu, "");
	let create = StateEventType::RoomCreate;
	let entry = store_outlier(services, &create, "", event_id, pdu).await?;

	save_room_state(services, room_id, Arc::new([entry].into())).await?;

	Ok((create.with_state_key(""), event_id.to_owned()))
}

/// Gives `user_id` the account data a join copies from `predecessor`.
///
/// The user tags the predecessor, and their `m.direct` entry for
/// `@bob:localhost` lists it. Their room push rule for it is disabled, so a
/// copy shows whether its enabled state travelled.
pub(crate) async fn put_predecessor_data(
	services: &Services,
	predecessor: &RoomId,
	user_id: &UserId,
) -> Result {
	services
		.account_data
		.update(Some(predecessor), user_id, RoomAccountDataEventType::Tag, &tags_event("u.work"))
		.await?;

	put_direct(services, user_id, json!({ "@bob:localhost": [predecessor] })).await?;
	put_disabled_room_rules(services, user_id, [predecessor]).await
}

/// Builds an `m.tag` event holding the one tag.
///
/// The tag carries no metadata: its value is an empty object.
pub(crate) fn tags_event(tag: &str) -> JsonValue {
	json!({ "type": "m.tag", "content": { "tags": { tag: {} } } })
}

/// Replaces `user_id`'s `m.direct` listing with `content`.
///
/// `content` is the listing itself, the event's `content` without its
/// envelope.
pub(crate) async fn put_direct(
	services: &Services,
	user_id: &UserId,
	content: JsonValue,
) -> Result {
	let event = JsonValue::Object(Map::from_iter([
		("type".to_owned(), "m.direct".into()),
		("content".to_owned(), content),
	]));

	let event_type = GlobalAccountDataEventType::Direct
		.to_cow_str()
		.into();

	services
		.account_data
		.update(None, user_id, event_type, &event)
		.await
}

/// Stores a ruleset for `user_id` holding a disabled room rule for each room.
///
/// The write replaces the user's global push-rules event, so any rules it held
/// before are gone.
pub(crate) async fn put_disabled_room_rules<'a, Rooms>(
	services: &Services,
	user_id: &UserId,
	rooms: Rooms,
) -> Result
where
	Rooms: IntoIterator<Item = &'a RoomId>,
{
	let event_type = GlobalAccountDataEventType::PushRules
		.to_cow_str()
		.into();

	services
		.account_data
		.update(None, user_id, event_type, &disabled_room_rules(rooms))
		.await
}

/// Replaces `user_id`'s push rules with the server's defaults and the display
/// name rule that MSC4210 retired.
///
/// A build older than that stored it as one of the defaults, so an upgrade
/// drops it.
#[tracing::instrument(level = "debug", skip(services))]
pub(crate) async fn put_retired_mention_rules(services: &Services, user_id: &UserId) -> Result {
	put_override(services, user_id, display_name_rule(RETIRED_RULE)).await
}

/// Replaces `user_id`'s push rules with the server's defaults and a rule of
/// their own that highlights any message holding their display name.
///
/// It has the condition of the retired rule, but as the user's own it stays.
#[tracing::instrument(level = "debug", skip(services))]
pub(crate) async fn put_display_name_rule(services: &Services, user_id: &UserId) -> Result {
	put_override(services, user_id, display_name_rule("display_name")).await
}

fn display_name_rule(rule_id: &str) -> JsonValue {
	json!({
		"rule_id": rule_id,
		"default": rule_id.starts_with('.'),
		"enabled": true,
		"conditions": [{ "kind": "contains_display_name" }],
		"actions": ["notify", { "set_tweak": "highlight" }],
	})
}

/// Gives `user_id` the server's default push rules and one more override, of
/// the highest priority, deciding any event in a room of `count` joined members
/// with `actions`.
///
/// The write replaces the user's global push-rules event.
pub(crate) async fn put_member_count_rule(
	services: &Services,
	user_id: &UserId,
	count: u64,
	actions: &JsonValue,
) -> Result {
	let rule = json!({
		"rule_id": "member_count",
		"default": false,
		"enabled": true,
		"conditions": [{ "kind": "room_member_count", "is": count.to_string() }],
		"actions": actions,
	});

	put_override(services, user_id, rule).await
}

/// Gives `user_id` the server's default push rules and one more override, of
/// the highest priority, that highlights any event whose sender may notify the
/// room.
///
/// The write replaces the user's global push-rules event.
pub(crate) async fn put_power_rule(services: &Services, user_id: &UserId) -> Result {
	let rule = json!({
		"rule_id": "sender_power",
		"default": false,
		"enabled": true,
		"conditions": [{ "kind": "sender_notification_permission", "key": "room" }],
		"actions": ["notify", { "set_tweak": "highlight" }],
	});

	put_override(services, user_id, rule).await
}

/// Replaces `user_id`'s push rules with the server's defaults and `rule`.
///
/// The rule goes first among the overrides, so it takes precedence over every
/// default rule.
async fn put_override(services: &Services, user_id: &UserId, rule: JsonValue) -> Result {
	let rules = PushRulesEvent {
		content: PushRulesEventContent { global: Ruleset::server_default(user_id) },
	};

	let event = with_override(to_value(rules)?, rule);
	let event_type = GlobalAccountDataEventType::PushRules
		.to_cow_str()
		.into();

	services
		.account_data
		.update(None, user_id, event_type, &event)
		.await
}

fn with_override(mut event: JsonValue, rule: JsonValue) -> JsonValue {
	event["content"]["global"]["override"]
		.as_array_mut()
		.expect("the default rules hold overrides")
		.insert(0, rule);

	event
}

/// Builds a push-rules event containing only disabled room rules, one per
/// supplied room.
///
/// The rules are disabled so a copy shows whether its enabled state travelled.
pub(crate) fn disabled_room_rules<'a, Rooms>(rooms: Rooms) -> JsonValue
where
	Rooms: IntoIterator<Item = &'a RoomId>,
{
	let disabled_room_rule = |room_id: &RoomId| {
		json!({
			"rule_id": room_id,
			"actions": [],
			"default": false,
			"enabled": false,
		})
	};

	let room_rules = rooms
		.into_iter()
		.map(disabled_room_rule)
		.collect();

	let event = json!({
		"type": "m.push_rules",
		"content": {
			"global": {
				"override": [],
				"content": [],
				"room": [],
				"sender": [],
				"underride": [],
			},
		},
	});

	with_room_rules(event, room_rules)
}

/// Sets a push-rules event's room rules.
///
/// The rules move in as built rather than being encoded again.
fn with_room_rules(mut event: JsonValue, rules: Vec<JsonValue>) -> JsonValue {
	event["content"]["global"]["room"] = JsonValue::Array(rules);
	event
}

/// Reads `user_id`'s `m.direct` listing, the event's `content`.
///
/// Read errors propagate; an event without a `content` key reads as JSON
/// `null`.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn direct(services: &Services, user_id: &UserId) -> Result<JsonValue> {
	services
		.account_data
		.get_global(user_id, GlobalAccountDataEventType::Direct)
		.map_ok(|mut event: JsonValue| {
			event
				.get_mut("content")
				.map_or(JsonValue::Null, JsonValue::take)
		})
		.await
}

/// Commits a client's global account data write for `user_id` as the holder of
/// that user's lock, then releases the lock.
///
/// The test's own guard is passed in: taking the lock again would leave the
/// write queued behind that guard.
pub(crate) async fn write_holding(
	services: &Services,
	updating: Updating,
	user_id: &UserId,
	kind: &GlobalAccountDataEventType,
	event: &JsonValue,
) -> Result {
	let event_type = kind.to_cow_str().into();
	let revision = Revision::new(None, user_id, event_type, Cow::Borrowed(event))?;
	let count = services.globals.next_count();

	services
		.account_data
		.stage(services.db.txn(), &updating, revision, *count)
		.await
		.execute();

	drop(count);
	drop(updating);

	Ok(())
}
