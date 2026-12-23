use ruma::{UserId, device_id, user_id};
use serde_json::json;

use super::{formatted_unsigned, member_pdu, member_pdu_with_raw_unsigned};
use crate::{
	Event,
	pdu::{DELAY_ID, PRIVATE_UNSIGNED, Pdu, Requester, SENDER_DEVICE},
};

#[test]
fn private_removal_keeps_other_unsigned_fields() {
	let unsigned = json!({ "age": 1, "transaction_id": "secret", DELAY_ID: "syd_secret" });
	let bob = device_less(user_id!("@bob:example.com"));
	let pdu = member_pdu(&unsigned).without_private_unless_sender(Some(bob));

	let unsigned = pdu.unsigned.expect("unsigned kept");

	assert_eq!(unsigned.json().get(), r#"{"age":1}"#, "removal changed the other fields");

	let escaped =
		member_pdu_with_raw_unsigned(r#"{ "\u0061ge": 1, "transaction_id": "secret" }"#);

	let escaped = unsigned_json(escaped.without_private_unless_sender(Some(bob)));

	assert_eq!(escaped, json!({ "age": 1 }), "an escaped key was not decoded");
}

#[test]
fn escaped_private_keys_are_removed() {
	let alice = Requester {
		user_id: user_id!("@alice:example.com"),
		device_id: Some(device_id!("DEV_B")),
	};

	let bob = device_less(user_id!("@bob:example.com"));
	let served = |unsigned: &str, requester| {
		let pdu = member_pdu_with_raw_unsigned(unsigned);

		unsigned_json(pdu.without_private_unless_sender(Some(requester)))
	};

	let escaped = |key: &str| key.replacen('_', r"\u005f", 1);

	for key in PRIVATE_UNSIGNED {
		let unsigned = format!(r#"{{ "age": 1, "{}": "secret" }}"#, escaped(key));

		assert!(!unsigned.contains(key), "{key} was not escaped");
		assert_eq!(served(&unsigned, bob), json!({ "age": 1 }), "another user saw {key}");
	}

	let marker = escaped(SENDER_DEVICE);
	let marked = format!(r#"{{ "age": 1, "transaction_id": "txn", "{marker}": "DEV_A" }}"#);
	let marker_only = format!(r#"{{ "age": 1, "{marker}": "DEV_A" }}"#);
	let form = member_pdu_with_raw_unsigned(&marker_only).without_sender_device();

	assert_eq!(served(&marked, alice), json!({ "age": 1 }), "another device saw the echo");
	assert_eq!(unsigned_json(form), json!({ "age": 1 }), "the appservice form kept the marker");

	let public = r#"{ "age": 1, "prev_content": { "topic": "a\nb" } }"#;
	let kept = json!({ "age": 1, "prev_content": { "topic": "a\nb" } });

	assert_eq!(served(public, bob), kept, "a backslash cost a public field");
}

fn device_less(user_id: &UserId) -> Requester<'_> { Requester { user_id, device_id: None } }

fn unsigned_json(pdu: Pdu) -> serde_json::Value {
	let unsigned = pdu.unsigned.expect("unsigned kept");

	serde_json::from_str(unsigned.json().get()).expect("valid unsigned")
}

#[test]
fn delay_id_is_served_to_its_sender_only() {
	let both = json!({ "age": 1, DELAY_ID: "syd_scheduled", "delay_id": "syd_stable" });
	let stable_only = json!({ "age": 1, "delay_id": "syd_stable" });

	served_to_its_sender_only(&both);
	served_to_its_sender_only(&stable_only);
}

fn served_to_its_sender_only(unsigned: &serde_json::Value) {
	let sender = served(unsigned, Some(device_less(user_id!("@alice:example.com"))));
	let other = served(unsigned, Some(device_less(user_id!("@bob:example.com"))));
	let nobody = served(unsigned, None);

	assert_eq!(&sender, unsigned, "the sender lost the delay ID");
	assert_eq!(other, json!({ "age": 1 }), "another user saw the delay ID in {unsigned}");
	assert_eq!(nobody, json!({ "age": 1 }), "no requester saw the delay ID in {unsigned}");
}

fn served(unsigned: &serde_json::Value, requester: Option<Requester<'_>>) -> serde_json::Value {
	unsigned_json(member_pdu(unsigned).without_private_unless_sender(requester))
}

#[test]
fn transaction_id_is_served_to_its_sending_device_only() {
	let alice = |device_id| {
		Some(Requester {
			user_id: user_id!("@alice:example.com"),
			device_id,
		})
	};

	let (sent_from, other) = (Some(device_id!("DEV_A")), Some(device_id!("DEV_B")));
	let delay_ids = json!({ "age": 1, DELAY_ID: "syd_scheduled", "delay_id": "syd_stable" });
	let echoed = json!({
		"age": 1,
		"transaction_id": "txn",
		DELAY_ID: "syd_scheduled",
		"delay_id": "syd_stable",
	});

	let stored = |marker: serde_json::Value| {
		json!({
			"age": 1,
			"transaction_id": "txn",
			DELAY_ID: "syd_scheduled",
			"delay_id": "syd_stable",
			SENDER_DEVICE: marker,
		})
	};

	let device_send = stored(json!("DEV_A"));
	let bob = Some(device_less(user_id!("@bob:example.com")));

	assert_eq!(
		served(&device_send, alice(sent_from)),
		echoed,
		"the sending device lost its echo"
	);

	assert_eq!(served(&device_send, alice(other)), delay_ids, "another device saw the echo");
	assert_eq!(served(&device_send, alice(None)), delay_ids, "no device saw a device's echo");
	assert_eq!(
		served(&device_send, bob),
		json!({ "age": 1 }),
		"another user saw a private field"
	);

	assert_eq!(served(&device_send, None), json!({ "age": 1 }), "nobody saw a private field");

	let device_less_send = stored(serde_json::Value::Null);

	assert_eq!(
		served(&device_less_send, alice(None)),
		echoed,
		"a device-less send lost its echo"
	);

	assert_eq!(
		served(&device_less_send, alice(sent_from)),
		delay_ids,
		"a device saw no device's echo"
	);

	assert_eq!(
		served(&echoed, alice(other)),
		echoed,
		"an event stored before the marker lost its echo"
	);

	let unreadable =
		member_pdu(&stored(json!(7))).without_private_unless_sender(alice(sent_from));

	assert!(unreadable.unsigned.is_none(), "kept unsigned data with an unreadable marker");
}

#[test]
fn appservice_form_drops_only_the_device_marker() {
	let private =
		json!({ "transaction_id": "txn", DELAY_ID: "syd_scheduled", "delay_id": "syd_stable" });

	let marked = json!({
		"transaction_id": "txn",
		DELAY_ID: "syd_scheduled",
		"delay_id": "syd_stable",
		SENDER_DEVICE: "DEV_A",
	});

	let form = |unsigned| unsigned_json(member_pdu(unsigned).without_sender_device());

	assert_eq!(form(&marked), private, "the appservice form kept the marker or lost a field");
	assert_eq!(
		form(&private),
		private,
		"the appservice form changed unsigned data with no marker"
	);
}

#[test]
fn push_form_drops_the_private_keys() {
	let unsigned = json!({
		"transaction_id": "txn",
		"org.matrix.msc4140.delay_id": "syd_scheduled",
		"delay_id": "syd_stable",
		"org.tuwunel.device_id": "DEV_A",
		"prev_content": { "membership": "invite" },
	});

	let form = member_pdu(&unsigned).to_push_format();
	let kept = json!({ "prev_content": { "membership": "invite" } });

	assert_eq!(formatted_unsigned(form.json()), kept, "push rules see a private field");
}

#[test]
fn private_removal_drops_unparsable_unsigned() {
	let requester = Some(device_less(user_id!("@bob:example.com")));
	let unparsable = [
		r#""transaction_id""#,
		r#"["org.matrix.msc4140.delay_id", "syd_secret"]"#,
		r#"["transaction_id", "secret"]"#,
		r#"{ "age": 1, "transaction_id": "secret", "transaction_id": "again" }"#,
	];

	for unsigned in unparsable {
		let stripped =
			member_pdu_with_raw_unsigned(unsigned).without_private_unless_sender(requester);

		assert!(stripped.unsigned.is_none(), "kept unparsable unsigned: {unsigned}");

		let served = member_pdu_with_raw_unsigned(unsigned).served_to(requester);
		let served = served.unsigned.expect("age added");
		let served: serde_json::Map<String, serde_json::Value> =
			serde_json::from_str(served.json().get()).expect("valid unsigned");

		assert_eq!(served.keys().collect::<Vec<_>>(), ["age"], "served part of: {unsigned}");
	}
}
