use ruma::CanonicalJsonObject;
use serde_json::{Value, from_value, json, to_value};

use super::{RoomPowerLevelsIntField, integer_levels};

#[test]
fn a_level_written_as_a_string_becomes_its_integer() {
	let texts = [(" +0050 ", 50), ("-5", -5), ("0100", 100), ("0", 0)];

	for (text, level) in texts {
		for field in RoomPowerLevelsIntField::ALL {
			let field = field.as_str();

			assert_eq!(rewritten(json!({ field: text })), json!({ field: level }), "{field}");
		}

		for field in ["events", "notifications", "users"] {
			let content = json!({ field: { "one": text, "two": 7 } });

			assert_eq!(
				rewritten(content),
				json!({ field: { "one": level, "two": 7 } }),
				"{field}"
			);
		}
	}
}

#[test]
fn what_the_rules_would_not_read_stays() {
	let content = json!({
		"ban": "fifty",
		"events": "50",
		"invite": null,
		"kick": "1_000",
		"redact": "9007199254740992",
		"users": { "@alice:localhost": "", "@bob:localhost": { "level": "50" } },
		"org.example.level": "50",
		"org.example.levels": { "ban": "50" },
	});

	assert_eq!(rewritten(content.clone()), content);
}

fn rewritten(content: Value) -> Value {
	let content: CanonicalJsonObject = from_value(content).expect("content is canonical");

	to_value(integer_levels(content)).expect("content serializes")
}
