use serde_json::{Value, json};
use tuwunel_core::{Result, err, ruma::push::Ruleset};

use super::{
	CaptureRx, EVENT_ID, Fixture, StubPusherConfig, decoded, expect_quiescent, expect_str,
	message_event_with, notification, recv, stub_pusher,
};

#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn legacy_actions(fixture: &Fixture<'_>) -> Result {
	let pushkey = "pk-legacy-actions";
	let config = StubPusherConfig::new(r#"{"rejected":[]}"#);
	let (pusher, _action, mut rx, _stub) = stub_pusher(fixture, pushkey, config).await?;

	let notify_ruleset = legacy_ruleset(&json!(["notify", "dont_notify"]))?;

	fixture
		.services
		.pusher
		.send_push_notice(fixture.user, &pusher, &notify_ruleset, fixture.pdu)
		.await?;

	expect_event_notice(&mut rx, "legacy-action notification").await?;

	let quiet_ruleset = legacy_ruleset(&json!(["dont_notify", "coalesce"]))?;

	fixture
		.services
		.pusher
		.send_push_notice(fixture.user, &pusher, &quiet_ruleset, fixture.pdu)
		.await?;

	expect_quiescent(&mut rx, "quiet legacy actions")
}

fn legacy_ruleset(actions: &Value) -> Result<Ruleset> { override_ruleset(&json!([]), actions) }

async fn expect_event_notice(rx: &mut CaptureRx, what: &str) -> Result {
	let (_path, body) = recv(rx).await?;
	let body = decoded(&body, what)?;

	expect_str(notification(&body)?, "event_id", EVENT_ID)
}

/// Push conditions see none of the sender's private unsigned fields.
///
/// A ruleset whose one rule keys on the device marker or the transaction ID
/// stays quiet for an event carrying both. The same rule on a dotted key kept
/// beside them delivers, which shows the escaped key shape matches.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn private_unsigned_unmatched(fixture: &Fixture<'_>) -> Result {
	let pushkey = "pk-private-unsigned";
	let config = StubPusherConfig::new(r#"{"rejected":[]}"#);
	let (pusher, _action, mut rx, _stub) = stub_pusher(fixture, pushkey, config).await?;
	let unsigned = json!({
		"transaction_id": "txn",
		"org.tuwunel.device_id": "PUSHDEV",
		"org.example.kept": "on",
	});

	let pdu = message_event_with(fixture.room_id, EVENT_ID, &unsigned)?;
	let notice = async |key: &str| {
		let condition = json!([{ "kind": "event_match", "key": key, "pattern": "*" }]);
		let ruleset = override_ruleset(&condition, &json!(["notify"]))?;

		fixture
			.services
			.pusher
			.send_push_notice(fixture.user, &pusher, &ruleset, &pdu)
			.await
	};

	notice(r"unsigned.org\.example\.kept").await?;

	expect_event_notice(&mut rx, "kept-key notification").await?;

	notice(r"unsigned.org\.tuwunel\.device_id").await?;
	expect_quiescent(&mut rx, "a rule on the device marker")?;

	notice("unsigned.transaction_id").await?;
	expect_quiescent(&mut rx, "a rule on the transaction ID")
}

fn override_ruleset(conditions: &Value, actions: &Value) -> Result<Ruleset> {
	serde_json::from_value(json!({
		"override": [{
			"rule_id": "tuwunel.test.override",
			"default": false,
			"enabled": true,
			"conditions": conditions,
			"actions": actions,
		}],
	}))
	.map_err(|e| err!("invalid test ruleset: {e}"))
}
