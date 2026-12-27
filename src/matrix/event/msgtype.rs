use serde::Deserialize;
use serde_json::{from_str, value::RawValue as RawJsonValue};
use tuwunel_core::{Err, Result, err};

use super::Event;

/// The type of a room message.
///
/// The state event types have no variant for it, so a state event of this type
/// is known by its text.
pub const MESSAGE_TYPE: &str = "m.room.message";

/// The `msgtype` of an `m.room.message` event's content.
///
/// Each type the specification defines has a variant, and any other value,
/// custom or unstable, reads as `Other`, so reading one never allocates.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
pub enum MsgType {
	/// An audio message, `m.audio`.
	#[serde(rename = "m.audio")]
	Audio,

	/// An action performed by the sender, `m.emote`.
	#[serde(rename = "m.emote")]
	Emote,

	/// A file message, `m.file`.
	#[serde(rename = "m.file")]
	File,

	/// An image message, `m.image`.
	#[serde(rename = "m.image")]
	Image,

	/// An in-room key verification request, `m.key.verification.request`.
	#[serde(rename = "m.key.verification.request")]
	KeyVerificationRequest,

	/// A location message, `m.location`.
	#[serde(rename = "m.location")]
	Location,

	/// An automated message no client may answer automatically, `m.notice`.
	#[serde(rename = "m.notice")]
	Notice,

	/// A notice from the server itself, `m.server_notice`.
	#[serde(rename = "m.server_notice")]
	ServerNotice,

	/// A plain text message, `m.text`.
	#[serde(rename = "m.text")]
	Text,

	/// A video message, `m.video`.
	#[serde(rename = "m.video")]
	Video,

	/// Any type the specification does not define.
	#[serde(other)]
	Other,
}

#[derive(Deserialize)]
struct Content {
	msgtype: Option<MsgType>,
}

#[derive(Deserialize)]
struct Required<'a> {
	#[serde(borrow)]
	msgtype: Option<&'a RawJsonValue>,

	#[serde(borrow)]
	body: Option<&'a RawJsonValue>,
}

/// Refuses the content of an `m.room.message` event whose `msgtype` or `body`
/// is missing or no string.
///
/// The spec has the server refuse such a message from its own clients, on
/// whichever route they send it, and names no code for it. Every other field is
/// left to the sender.
pub fn check_message_content(content: &RawJsonValue) -> Result {
	// A struct reads from an array too, by position.
	if !content.get().starts_with('{') {
		return Err!(Request(BadJson("Message content is not an object.")));
	}

	let Required { msgtype, body } = from_str(content.get())
		.map_err(|e| err!(Request(BadJson("Invalid message content: {e}"))))?;

	let is_text =
		|value: Option<&RawJsonValue>| value.is_some_and(|value| value.get().starts_with('"'));

	[("msgtype", msgtype), ("body", body)]
		.into_iter()
		.find(|&(_, value)| !is_text(value))
		.map_or(Ok(()), |(field, _)| {
			Err!(Request(BadJson("A message needs a `{field}` string.")))
		})
}

pub(super) fn content_msgtype<E: Event>(event: &E) -> Option<MsgType> {
	event
		.get_content()
		.ok()
		.and_then(|content: Content| content.msgtype)
}

#[cfg(test)]
mod tests {
	use serde_json::from_str;

	use super::check_message_content;

	#[test]
	fn a_message_is_an_object_with_both_strings() {
		let check = |content| check_message_content(from_str(content).expect("content is JSON"));

		check(r#"{"msgtype":"m.text","body":"","format":5}"#).expect("both are strings");

		for content in [
			r#"["m.text","by position"]"#,
			r#"{"msgtype":"m.text"}"#,
			r#"{"msgtype":"m.text","body":5}"#,
			r#"{"msgtype":null,"body":"text"}"#,
			"null",
		] {
			check(content).expect_err(content);
		}
	}
}
