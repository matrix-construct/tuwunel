#![cfg(test)]

use std::{fs::remove_dir_all, net::TcpListener};

use serde_json::{Value, json};
use tuwunel::{Args, Runtime, Server, async_run, async_start, async_stop};
use tuwunel_core::{
	Err, Result,
	ruma::{
		EventId, RoomId, UserId,
		events::{
			GlobalAccountDataEventType,
			push_rules::{PushRulesEvent, PushRulesEventContent},
		},
		push::{PredefinedOverrideRuleId, Ruleset},
	},
	utils::BoolExt,
};
use tuwunel_service::Services;

use self::{
	client::{Client, register, wait_until_ready},
	msc3664::{CONDITION_KIND, highlighted, notified, public_room},
};

mod client;
mod msc3664;

#[expect(dead_code)] // Only the event PUT is used from the event add-on.
#[path = "client/event.rs"]
mod event;

#[path = "client/get.rs"]
mod get;

#[expect(dead_code)] // Only the self-membership action is used from the add-on.
#[path = "client/membership.rs"]
mod membership;

#[path = "client/put.rs"]
mod put;

const AUTHOR_TOKEN: &str = "msc3664-related-event-match-author-token";
const READER_TOKEN: &str = "msc3664-related-event-match-reader-token";

/// Drives an MSC3664 push rule end to end over the client API.
///
/// The author writes an `im.nheko.msc3664.related_event_match` rule for
/// annotations of their own events, and a reaction from another user must then
/// notify them. A reaction to somebody else's event exercises the same rule and
/// must not, which is what shows the condition reads the related event's sender
/// rather than merely the relation type.
///
/// The paired `msc3664_disabled` binary holds the other half, that the same
/// rule shape matches nothing while the option is unset.
#[test]
fn reaction_to_my_message_notifies_me() -> Result {
	let listener = TcpListener::bind(("127.0.0.1", 0))?;
	let port = listener.local_addr()?.port();

	let db_path = Args::test_database_path("msc3664-reaction");

	let args = Args::default_test(&["fresh", "cleanup"])
		.with_database_path(&db_path)
		.with_loopback_listener(port)
		.with_option("listening=true")
		.with_option("push.msc3664_related_event_match=true");

	let runtime = Runtime::new(Some(&args))?;
	let server = Server::new(Some(&args), Some(&runtime))?;
	let result = runtime.block_on(async {
		let services = async_start(&server).await?;
		let base = format!("http://127.0.0.1:{port}");

		drop(listener);

		let exercise = async {
			let outcome = exercise(&services, &base).await;
			let shutdown = server.server.shutdown();

			outcome.and(shutdown)
		};

		let (run_result, outcome) = tokio::join!(async_run(&server), exercise);

		drop(services);
		async_stop(&server).await?;
		run_result?;

		outcome
	});

	drop(runtime);
	remove_dir_all(&db_path).ok();

	result
}

async fn exercise(services: &Services, base: &str) -> Result {
	wait_until_ready(services, base).await?;

	let author = register(services, "msc3664author", AUTHOR_TOKEN).await?;

	register(services, "msc3664reader", READER_TOKEN).await?;

	let writer = Client { services, base, token: AUTHOR_TOKEN };
	let reader = Client { services, base, token: READER_TOKEN };

	old_rulesets_gain_reply(services, &writer, &author).await?;

	let room = writer.create_room(&public_room()).await?;

	reader.act(&room, "join").await?;

	if writer.condition_capability().await?.is_none() {
		return Err!("the condition is evaluated but its capability is not advertised");
	}

	let rule = json!({
		"conditions": [{
			"kind": CONDITION_KIND,
			"rel_type": "m.annotation",
			"key": "sender",
			"pattern": author.as_str(),
		}],
		"actions": ["notify"],
	});

	writer
		.set_push_rule("msc3664_reactions_to_me", &rule)
		.await?;

	let mine = writer
		.send(
			&room,
			"m.room.message",
			"t1",
			&json!({
				"msgtype": "m.text",
				"body": "Dinner at 7?",
			}),
		)
		.await?;

	// The author sent it, so nothing so far has notified them.
	let before = services
		.pusher
		.notification_count(&author, &room)
		.await;

	reader.react(&room, &mine, "t2").await?;

	if notified(services, &author, &room, before.saturating_add(1))
		.await
		.is_false()
	{
		return Err!("a reaction to the author's own message did not notify them");
	}

	// Somebody else's message, which notifies the author on its own. Letting
	// this one lag would sample the baseline low and fail the case below.
	let theirs = reader
		.send(
			&room,
			"m.room.message",
			"t3",
			&json!({
				"msgtype": "m.text",
				"body": "Works for me",
			}),
		)
		.await?;

	if notified(services, &author, &room, before.saturating_add(2))
		.await
		.is_false()
	{
		return Err!("the other user's message did not notify the author");
	}

	let baseline = services
		.pusher
		.notification_count(&author, &room)
		.await;

	reader.react(&room, &theirs, "t4").await?;

	// The same rule sees a relation whose target the author did not send, so it
	// must fall through to the default rule suppressing reactions.
	if notified(services, &author, &room, baseline.saturating_add(1)).await {
		return Err!("a reaction to another user's message notified the author");
	}

	replies_notify(services, &reader, &author, &room, &mine).await?;
	cross_room_relations_are_not_followed(services, &writer, &reader, &author, &room).await?;
	private_fields_are_not_matched(services, &writer, &reader, &author, &room).await
}

async fn old_rulesets_gain_reply(
	services: &Services,
	client: &Client<'_>,
	author: &UserId,
) -> Result {
	let ty = GlobalAccountDataEventType::PushRules;
	let event = PushRulesEvent {
		content: PushRulesEventContent { global: Ruleset::new() },
	};
	let event = serde_json::to_value(event)?;

	services
		.account_data
		.update(None, author, ty.to_string().into(), &event)
		.await?;

	let rules = push_rules(client).await?;
	let has_reply = rules
		.get("global")
		.and_then(|global| global.get("override"))
		.and_then(Value::as_array)
		.is_some_and(|rules| {
			rules.iter().any(|rule| {
				rule.get("rule_id")
					.and_then(Value::as_str)
					.is_some_and(|rule_id| rule_id == PredefinedOverrideRuleId::Reply.as_str())
			})
		});

	if has_reply.is_false() {
		return Err!("an existing ruleset did not gain the default reply rule");
	}

	Ok(())
}

/// Fetch the caller's current rules, exercising the stored-ruleset repair path.
async fn push_rules(client: &Client<'_>) -> Result<Value> {
	client
		.services
		.client
		.clients
		.default
		.get(format!("{}/_matrix/client/v3/pushrules/", client.base))
		.bearer_auth(client.token)
		.send()
		.await?
		.error_for_status()?
		.json::<Value>()
		.await
		.map_err(Into::into)
}

/// The default reply rule matches a reply, while a thread's fallback does not.
///
/// Both events target the author's message, so the rule's fallback setting
/// determines the result.
async fn replies_notify(
	services: &Services,
	reader: &Client<'_>,
	author: &UserId,
	room: &RoomId,
	mine: &EventId,
) -> Result {
	let before = services
		.pusher
		.highlight_count(author, room)
		.await;

	reader
		.send(
			room,
			"m.room.message",
			"t5",
			&json!({
				"msgtype": "m.text",
				"body": "Sounds good",
				"m.relates_to": { "m.in_reply_to": { "event_id": mine } },
			}),
		)
		.await?;

	if highlighted(services, author, room, before.saturating_add(1))
		.await
		.is_false()
	{
		return Err!("a reply to the author's message did not highlight");
	}

	let baseline = services
		.pusher
		.highlight_count(author, room)
		.await;

	reader
		.send(
			room,
			"m.room.message",
			"t6",
			&json!({
				"msgtype": "m.text",
				"body": "In the thread",
				"m.relates_to": {
					"rel_type": "m.thread",
					"event_id": mine,
					"is_falling_back": true,
					"m.in_reply_to": { "event_id": mine },
				},
			}),
		)
		.await?;

	if highlighted(services, author, room, baseline.saturating_add(1)).await {
		return Err!("a thread's reply fallback was matched as a reply");
	}

	Ok(())
}

/// A relation naming an event in another room is not followed.
///
/// The target is one the author sent, so the rule would match it on sender
/// alone; only the room check keeps the condition from reading an event the
/// reacting user need not be able to see.
async fn cross_room_relations_are_not_followed(
	services: &Services,
	writer: &Client<'_>,
	reader: &Client<'_>,
	author: &UserId,
	room: &RoomId,
) -> Result {
	let elsewhere = writer.create_room(&public_room()).await?;
	let hidden = writer
		.send(
			&elsewhere,
			"m.room.message",
			"t7",
			&json!({
				"msgtype": "m.text",
				"body": "Somewhere the reader is not",
			}),
		)
		.await?;

	let baseline = services
		.pusher
		.notification_count(author, room)
		.await;

	reader.react(room, &hidden, "t8").await?;

	if notified(services, author, room, baseline.saturating_add(1)).await {
		return Err!("a relation into another room was followed");
	}

	Ok(())
}

/// The related event is matched without its sender's private unsigned fields.
///
/// A rule on the related event's device marker must never match. The same rule
/// on a dotted content key the related event carries highlights, which shows
/// the escaped key shape matches.
async fn private_fields_are_not_matched(
	services: &Services,
	writer: &Client<'_>,
	reader: &Client<'_>,
	author: &UserId,
	room: &RoomId,
) -> Result {
	let rule = |key: &str| {
		json!({
			"conditions": [{
				"kind": CONDITION_KIND,
				"rel_type": "m.annotation",
				"key": key,
				"pattern": "*",
			}],
			"actions": ["notify", { "set_tweak": "highlight" }],
		})
	};

	writer
		.set_push_rule("msc3664_marker", &rule(r"unsigned.org\.tuwunel\.device_id"))
		.await?;

	writer
		.set_push_rule("msc3664_control", &rule(r"content.org\.example\.probe"))
		.await?;

	let control = json!({ "msgtype": "m.text", "body": "Control", "org.example.probe": "on" });
	let control = writer
		.send(room, "m.room.message", "t9", &control)
		.await?;

	let marked = json!({ "msgtype": "m.text", "body": "Marked" });
	let marked = writer
		.send(room, "m.room.message", "t10", &marked)
		.await?;

	let before = services
		.pusher
		.highlight_count(author, room)
		.await;

	reader.react(room, &control, "t11").await?;

	if highlighted(services, author, room, before.saturating_add(1))
		.await
		.is_false()
	{
		return Err!("a rule on the related event's content key did not match");
	}

	let baseline = services
		.pusher
		.highlight_count(author, room)
		.await;

	reader.react(room, &marked, "t12").await?;

	if highlighted(services, author, room, baseline.saturating_add(1)).await {
		return Err!("a rule on the related event's device marker matched");
	}

	Ok(())
}
