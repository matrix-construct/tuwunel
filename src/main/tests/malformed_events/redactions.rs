use serde_json::{Value, json};
use tuwunel_core::Result;
use tuwunel_service::Services;

use super::{ALICE, signed_in, stored};

/// Before version 11 a redaction names its target at the top level alone.
///
/// From version 11 on it is the content that names it, and the top level repeats it
/// for servers that read no other place.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn redactions(services: &Services, base: &str) -> Result {
	let (_, alice) = signed_in(services, base, ALICE).await?;

	for (version, in_content) in [("10", false), ("11", true)] {
		let room = alice
			.create_room(&json!({ "room_version": version }))
			.await?;

		let first = alice.send_text(&room, "first", "first").await?;
		let second = alice.send_text(&room, "second", "second").await?;
		let path = format!("rooms/{room}/send/m.room.redaction/sent");
		let content = json!({ "redacts": first, "reason": "sent", "org.example.note": 1 });
		let sent = alice.put_event(&path, &content).await?;
		let named = alice.redact(&room, &second, "named").await?;

		for (redaction, target) in [(&sent, &first), (&named, &second)] {
			let event = stored(services, redaction).await?;
			let held = event["content"].get("redacts");
			let wanted = in_content.then(|| json!(target));

			assert_eq!(event["redacts"], json!(target), "version {version}: {event}");
			assert_eq!(held, wanted.as_ref(), "version {version}: {event}");

			let served = alice.event(&room, redaction).await?;
			let redacted = alice.event(&room, target).await?;

			assert_named_twice(&served, &json!(target));
			assert_eq!(redacted["content"], json!({}), "version {version}: {redacted}");
		}

		let served = alice.event(&room, &sent).await?;

		assert_eq!(served["content"], content, "a field was lost: {served}");
	}

	Ok(())
}

fn assert_named_twice(redaction: &Value, target: &Value) {
	assert_eq!(redaction["redacts"], *target, "{redaction}");
	assert_eq!(redaction["content"]["redacts"], *target, "{redaction}");
}
