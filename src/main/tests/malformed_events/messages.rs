use reqwest::{Method, StatusCode};
use serde_json::json;
use tuwunel_core::Result;
use tuwunel_service::Services;

use super::{ALICE, latest::latest, refused::refused, signed_in};

/// A message needs a `msgtype` and a `body`, both text, whichever route sends it.
///
/// An unknown `msgtype`, an edit without new content and any other event type
/// are the sender's affair.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn messages(services: &Services, base: &str) -> Result {
	let (_, alice) = signed_in(services, base, ALICE).await?;
	let room = alice.create_room(&json!({})).await?;
	let before = latest(services, &room).await?;
	let refusals = [
		("msgtype", json!({})),
		("msgtype", json!({ "body": "no type" })),
		("msgtype", json!({ "msgtype": 5, "body": "numeric type" })),
		("msgtype", json!({ "msgtype": null, "body": "null type" })),
		("body", json!({ "msgtype": "m.text" })),
		("body", json!({ "msgtype": "m.text", "body": 5 })),
		("body", json!({ "msgtype": "m.text", "body": null })),
	];

	let paths = [
		"send/m.room.message/refused",
		"send/m.room.message/refused?org.matrix.msc4140.delay=60000",
		"state/m.room.message/key",
		"state/m.room.message/key?org.matrix.msc4140.delay=60000",
	]
	.map(|path| alice.url(&format!("rooms/{room}/{path}")));

	for (field, content) in &refusals {
		for url in &paths {
			let response = alice.request(Method::PUT, url, content).await?;
			let error = refused(response, StatusCode::BAD_REQUEST, "M_BAD_JSON").await?;
			let named = error["error"]
				.as_str()
				.is_some_and(|text| text.contains(&format!("`{field}`")));

			assert!(named, "{content} is refused without naming {field}: {error}");
		}
	}

	assert_eq!(latest(services, &room).await?, before, "a refused message was stored");

	let initial = json!({ "type": "m.room.message", "content": { "msgtype": "m.text" } });
	let response = alice
		.post_url(&alice.url("createRoom"), &json!({ "initial_state": [initial] }))
		.await?;

	refused(response, StatusCode::BAD_REQUEST, "M_BAD_JSON").await?;

	let path = format!("rooms/{room}/send/m.room.create/refused");
	let response = alice
		.request(Method::PUT, &alice.url(&path), &json!({ "room_version": "11" }))
		.await?;

	refused(response, StatusCode::BAD_REQUEST, "M_BAD_JSON").await?;

	let text = alice.send_text(&room, "text", "text").await?;
	let edit = json!({
		"msgtype": "m.text",
		"body": "* edited",
		"m.new_content": {},
		"m.relates_to": { "rel_type": "m.replace", "event_id": text },
	});

	let accepted = [
		("m.room.message", json!({ "msgtype": "org.example.custom", "body": "" })),
		("m.room.message", edit),
		("org.example.message", json!({ "body": 5 })),
		("m.sticker", json!({ "body": "no url" })),
	];

	for (index, (event_type, content)) in accepted.iter().enumerate() {
		let path = format!("rooms/{room}/send/{event_type}/accepted-{index}");
		let event_id = alice.put_event(&path, content).await?;

		assert_eq!(latest(services, &room).await?, event_id, "{content} was not stored");
	}

	Ok(())
}
