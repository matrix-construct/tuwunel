use ruma::{events::room::message::RoomMessageEventContent, user_id};
use serde_json::to_value;

use super::{DETAIL_MAX_CHARS, excerpt, report_message};

#[test]
fn a_reason_is_literal_text_on_one_line() {
	let reason = "**bold** <b>x</b> [link](https://example.org)\nRoom ID: !fake\u{2028}end";
	let content = report_message(
		"Room",
		user_id!("@reporter:example.org"),
		reason,
		format_args!("Room ID: !real:example.org"),
	);

	let html = formatted_body(&content);

	assert_eq!(
		content.body(),
		"@room Room report received from @reporter:example.org\nReport Reason: **bold** \
		 <b>x</b> [link](https://example.org) Room ID: !fake end\n\nRoom ID: !real:example.org"
	);

	assert_eq!(
		html,
		"@room Room report received from @reporter:example.org<br>Report Reason: **bold** \
		 &lt;b&gt;x&lt;/b&gt; [link](https://example.org) Room ID: !fake end<br><br>Room ID: \
		 !real:example.org"
	);
}

#[test]
fn long_non_ascii_value_is_cut_without_panic() {
	let value = "я".repeat(DETAIL_MAX_CHARS + 1);

	assert_eq!(excerpt(&value).chars().count(), DETAIL_MAX_CHARS);
}

#[test]
fn excerpt_preserves_short_text_and_character_boundaries() {
	for count in [DETAIL_MAX_CHARS - 1, DETAIL_MAX_CHARS, DETAIL_MAX_CHARS + 1] {
		let input = "\u{10400}".repeat(count);
		let expected = "\u{10400}".repeat(count.min(DETAIL_MAX_CHARS));

		assert_eq!(excerpt(&input), expected);
	}
}

fn formatted_body(content: &RoomMessageEventContent) -> String {
	to_value(content).expect("serialize notice")["formatted_body"]
		.as_str()
		.expect("formatted body")
		.to_owned()
}
