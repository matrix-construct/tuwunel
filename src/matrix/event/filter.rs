use std::mem::take;

use ruma::{
	RoomId, UserId,
	api::client::filter::{Filter, RoomEventFilter, RoomFilter, UrlFilter},
	serde::Raw,
};
use serde_json::{Map, Value};
use smallvec::SmallVec;
use tuwunel_core::{
	is_equal_to,
	utils::{set::is_admitted, string::matches_wildcard},
};

use super::{
	Event,
	sticky::{STICKY_KEY, STICKY_TTL_KEY, STICKY_TTL_UNSTABLE_KEY, STICKY_UNSTABLE_KEY},
};

/// Segments of one `event_fields` entry; most paths are one or two deep.
type FieldPath = SmallVec<[String; 2]>;

/// Tests values against a Matrix filter.
///
/// Implementations apply the allow and deny lists relevant to the value being
/// tested. A value matches only when every applicable filter condition accepts
/// it.
pub trait Matches<T> {
	/// Returns whether the supplied value satisfies this filter.
	///
	/// The value type selects which filter fields participate in the
	/// comparison. Built-in implementations reject deny-list matches before
	/// accepting allow-list matches.
	fn matches(&self, t: T) -> bool;
}

impl<E: Event> Matches<&E> for RoomEventFilter {
	#[inline]
	fn matches(&self, event: &E) -> bool {
		self.matches(event.sender())
			&& self.matches(event.room_id())
			&& self.matches(&*event.kind().to_cow_str())
			&& matches_url(event, self)
	}
}

/// Settles the sender lists alone, for a caller that knows no more yet.
///
/// The room, the type and the content are still to be judged.
impl Matches<&UserId> for RoomEventFilter {
	#[inline]
	fn matches(&self, sender: &UserId) -> bool {
		is_admitted(sender, self.senders.as_deref(), &self.not_senders)
	}
}

/// Settles the room lists alone, for a caller that gathers one room's events.
///
/// The sender, the type and the content are still to be judged.
impl Matches<&RoomId> for RoomEventFilter {
	#[inline]
	fn matches(&self, room_id: &RoomId) -> bool {
		is_admitted(room_id, self.rooms.as_deref(), &self.not_rooms)
	}
}

/// Settles the type lists alone, which needs no event.
///
/// An event of an admitted type can still fail the filter's other conditions.
impl Matches<&str> for RoomEventFilter {
	#[inline]
	fn matches(&self, kind: &str) -> bool {
		admits_type(kind, self.types.as_deref(), &self.not_types)
	}
}

impl Matches<&RoomId> for RoomFilter {
	#[inline]
	fn matches(&self, room_id: &RoomId) -> bool {
		is_admitted(room_id, self.rooms.as_deref(), &self.not_rooms)
	}
}

impl Matches<&UserId> for Filter {
	#[inline]
	fn matches(&self, sender: &UserId) -> bool {
		is_admitted(sender, self.senders.as_deref(), &self.not_senders)
	}
}

impl Matches<&str> for Filter {
	#[inline]
	fn matches(&self, kind: &str) -> bool {
		admits_type(kind, self.types.as_deref(), &self.not_types)
	}
}

fn admits_type(kind: &str, allow: Option<&[String]>, deny: &[String]) -> bool {
	!names_type(deny, kind) && allow.is_none_or(|types| names_type(types, kind))
}

/// Returns whether a type list names an event type, literally or by pattern.
///
/// The literals go first, so a type listed by its name costs no pattern search.
fn names_type(types: &[String], kind: &str) -> bool {
	types.iter().any(is_equal_to!(kind))
		|| types
			.iter()
			.any(|pattern| matches_wildcard(pattern, kind))
}

fn matches_url<E: Event>(event: &E, filter: &RoomEventFilter) -> bool {
	let Some(url_filter) = filter.url_filter.as_ref() else {
		return true;
	};

	//TODO: might be better to use Ruma's Raw rather than serde here
	let url = event.get_content_as_value().get("url").is_some();

	match url_filter {
		| UrlFilter::EventsWithUrl => url,
		| UrlFilter::EventsWithoutUrl => !url,
	}
}

/// Restrict a serialized event to the requested `event_fields` per MSC3980,
/// returning it unchanged when no filter is set so the common sync pays
/// nothing.
///
/// The deserialize and reserialize happen only when `event_fields` is `Some`.
#[must_use]
pub fn trim_event_fields<T>(raw: Raw<T>, event_fields: Option<&[String]>) -> Raw<T> {
	// Identity keys clients rely on are always kept; the spec permits a superset.
	const ALWAYS_KEEP: [&str; 6] =
		["event_id", "type", "sender", "origin_server_ts", "state_key", "room_id"];

	let Some(fields) = event_fields else {
		return raw;
	};

	let Ok(Value::Object(source)) = raw.deserialize_as::<Value>() else {
		return raw;
	};

	let mut out: Map<String, Value> = ALWAYS_KEEP
		.into_iter()
		.filter_map(|key| {
			source
				.get(key)
				.map(|value| (key.to_owned(), value.clone()))
		})
		.collect();

	for field in fields {
		copy_field_path(&source, &mut out, &split_field(field));
	}

	keep_sticky(&source, &mut out);

	Raw::from_json_value(&Value::Object(out))
}

/// Keeps what marks an event copy as sticky, and each copy nested in it that
/// trimming left a part of (MSC4354).
///
/// A client recognizes a sticky copy by its object and its remaining time, and
/// may read either name of each. An event's content is its sender's own and
/// holds no copy.
fn keep_sticky(source: &Map<String, Value>, out: &mut Map<String, Value>) {
	if [STICKY_KEY, STICKY_UNSTABLE_KEY]
		.iter()
		.any(|name| source.contains_key(*name))
	{
		copy_sticky_marks(source, out);
	}

	out.iter_mut()
		.filter(|(key, _)| *key != "content")
		.filter_map(|(key, child)| {
			source
				.get(key)?
				.as_object()
				.zip(child.as_object_mut())
		})
		.for_each(|(source, out)| keep_sticky(source, out));
}

fn copy_sticky_marks(source: &Map<String, Value>, out: &mut Map<String, Value>) {
	for name in [STICKY_KEY, STICKY_UNSTABLE_KEY] {
		copy_field_path(source, out, &[name]);
	}

	for name in [STICKY_TTL_KEY, STICKY_TTL_UNSTABLE_KEY] {
		copy_field_path(source, out, &["unsigned", name]);
	}
}

/// Copy the leaf or subtree at `segments` from `source` into the same nested
/// path in `out`, creating intermediate objects as needed; an absent or
/// non-object path is skipped.
fn copy_field_path<S: AsRef<str>>(
	source: &Map<String, Value>,
	out: &mut Map<String, Value>,
	segments: &[S],
) {
	let Some((head, rest)) = segments.split_first() else {
		return;
	};

	let head = head.as_ref();
	let Some(value) = source.get(head) else {
		return;
	};

	if rest.is_empty() {
		out.insert(head.to_owned(), value.clone());
		return;
	}

	let Value::Object(child) = value else {
		return;
	};

	if let Value::Object(child_out) = out
		.entry(head.to_owned())
		.or_insert_with(|| Value::Object(Map::new()))
	{
		copy_field_path(child, child_out, rest);
	}
}

/// Split one `event_fields` entry into its segments, inverting the MSC3873
/// escape grammar used by ruma's `escape_key`: `\.` is a literal dot inside the
/// current segment, `\\` a literal backslash, any other `\X` is kept verbatim,
/// and an unescaped `.` ends the segment.
fn split_field(field: &str) -> FieldPath {
	let mut segments = FieldPath::new();
	let mut current = String::new();
	let mut chars = field.chars();
	while let Some(c) = chars.next() {
		match c {
			| '\\' => match chars.next() {
				| Some('.') => current.push('.'),
				| Some('\\') | None => current.push('\\'),
				| Some(other) => {
					current.push('\\');
					current.push(other);
				},
			},
			| '.' => {
				segments.push(take(&mut current));
			},
			| other => current.push(other),
		}
	}

	segments.push(current);
	segments
}

#[cfg(test)]
mod tests {
	use ruma::{
		api::client::filter::{Filter, RoomEventFilter, UrlFilter},
		event_id, room_id,
		serde::Raw,
		user_id,
	};
	use serde_json::{Value, json};

	use super::{Matches, split_field, trim_event_fields};
	use crate::pdu::PduEvent;

	fn segments(field: &str) -> Vec<String> { split_field(field).into_vec() }

	#[test]
	fn trimming_keeps_the_sticky_key_and_remaining_time() {
		let event: Raw<Value> = Raw::new(&json!({
			"event_id": "$event:example.com",
			"type": "org.matrix.msc3401.call.member",
			"content": { "body": "x" },
			"sticky": { "duration_ms": 600_000 },
			"msc4354_sticky": { "duration_ms": 600_000 },
			"unsigned": {
				"age": 4,
				"sticky_duration_remaining_ms": 500_000,
				"msc4354_sticky_duration_ttl_ms": 500_000,
			},
		}))
		.expect("test event serializes");

		let fields = ["content.body".to_owned()];
		let trimmed: Value = trim_event_fields(event, Some(&fields))
			.deserialize()
			.expect("trimmed event deserializes");

		let remaining = json!({
			"sticky_duration_remaining_ms": 500_000,
			"msc4354_sticky_duration_ttl_ms": 500_000,
		});

		assert_eq!(trimmed["sticky"], json!({ "duration_ms": 600_000 }));
		assert_eq!(trimmed["msc4354_sticky"], json!({ "duration_ms": 600_000 }));
		assert_eq!(trimmed["unsigned"], remaining);
		assert_eq!(trimmed["content"], json!({ "body": "x" }));
	}

	/// A filter that keeps a part of a nested copy keeps its sticky marks.
	///
	/// One that drops the copy brings none of it back.
	#[test]
	fn trimming_keeps_the_sticky_marks_of_a_nested_copy() {
		let copy = json!({
			"event_id": "$nested:example.com",
			"sender": "@alice:example.com",
			"sticky": { "duration_ms": 600_000 },
			"msc4354_sticky": { "duration_ms": 600_000 },
			"unsigned": {
				"age": 4,
				"sticky_duration_remaining_ms": 500_000,
				"msc4354_sticky_duration_ttl_ms": 500_000,
			},
		});

		let latest = json!({
			"event_id": "$latest:example.com",
			"unsigned": { "m.relations": { "m.replace": copy } },
		});

		let event = json!({
			"event_id": "$event:example.com",
			"type": "m.room.message",
			"unsigned": {
				"redacted_because": copy,
				"m.relations": {
					"m.replace": copy,
					"m.thread": { "count": 1, "latest_event": latest },
				},
			},
		});

		let trim = |field: &str| -> Value {
			let event: Raw<Value> = Raw::new(&event).expect("test event serializes");

			trim_event_fields(event, Some(&[field.to_owned()]))
				.deserialize()
				.expect("trimmed event deserializes")
		};

		let kept = json!({
			"event_id": "$nested:example.com",
			"sticky": { "duration_ms": 600_000 },
			"msc4354_sticky": { "duration_ms": 600_000 },
			"unsigned": {
				"sticky_duration_remaining_ms": 500_000,
				"msc4354_sticky_duration_ttl_ms": 500_000,
			},
		});

		let cases = [
			("unsigned.redacted_because.event_id", "/unsigned/redacted_because"),
			(r"unsigned.m\.relations.m\.replace.event_id", "/unsigned/m.relations/m.replace"),
			(
				r"unsigned.m\.relations.m\.thread.latest_event.unsigned.m\.relations.m\.replace.event_id",
				"/unsigned/m.relations/m.thread/latest_event/unsigned/m.relations/m.replace",
			),
		];

		for (field, pointer) in cases {
			assert_eq!(trim(field).pointer(pointer), Some(&kept), "kept by {field}");
			assert_eq!(trim("sender").pointer(pointer), None, "brought back at {pointer}");
		}
	}

	#[test]
	fn split_simple_path() {
		assert_eq!(segments("content.body"), ["content", "body"]);
	}

	#[test]
	fn split_escaped_dot() {
		assert_eq!(segments(r"content.m\.relates_to"), ["content", "m.relates_to"]);
	}

	#[test]
	fn split_escaped_backslash_then_dot() {
		assert_eq!(segments(r"a\\.b"), [r"a\", "b"]);
	}

	#[test]
	fn split_reserved_escape_kept_verbatim() {
		assert_eq!(segments(r"weird\x"), [r"weird\x"]);
	}

	#[test]
	fn split_trailing_backslash() {
		assert_eq!(segments(r"foo\"), [r"foo\"]);
	}

	#[test]
	fn types_match_literally_or_by_pattern() {
		let types = |types: &[&str]| {
			types
				.iter()
				.copied()
				.map(ToOwned::to_owned)
				.collect()
		};

		for (listed, expected) in [
			(["m.room.name", "m.other"], true),
			(["m.other", "m.room.*"], true),
			(["m.other", "*.name"], true),
			(["m.other", "m.room?name"], false),
			(["m.other", "m.room"], false),
		] {
			let allow = RoomEventFilter {
				types: Some(types(&listed)),
				..Default::default()
			};

			let deny = RoomEventFilter {
				not_types: types(&listed),
				..Default::default()
			};

			assert_eq!(allow.matches("m.room.name"), expected, "allowed by {listed:?}");
			assert_eq!(!deny.matches("m.room.name"), expected, "denied by {listed:?}");
		}
	}

	#[test]
	fn a_denied_type_loses_to_no_allowance() {
		let types = |types: &[&str]| {
			types
				.iter()
				.copied()
				.map(ToOwned::to_owned)
				.collect()
		};

		let filter = |allow: Option<&[&str]>, deny: &[&str]| Filter {
			types: allow.map(types),
			not_types: types(deny),
			..Default::default()
		};

		for (allow, deny, expected) in [
			(None, [].as_slice(), true),
			(Some([].as_slice()), [].as_slice(), false),
			(Some(["*"].as_slice()), ["m.presence"].as_slice(), false),
			(Some(["m.presence"].as_slice()), ["m.*"].as_slice(), false),
			(Some(["m.other", "m.pres*"].as_slice()), ["m.other"].as_slice(), true),
		] {
			assert_eq!(filter(allow, deny).matches("m.presence"), expected, "{allow:?} {deny:?}");
		}
	}

	#[test]
	fn a_url_of_any_type_counts() {
		for (content, expected) in [
			(json!({ "url": "mxc://localhost/a" }), true),
			(json!({ "url": null }), true),
			(json!({ "url": {} }), true),
			(json!({ "info": { "url": "mxc://localhost/a" } }), false),
		] {
			let event = message(&content);
			let filter = |url_filter| RoomEventFilter {
				url_filter: Some(url_filter),
				..Default::default()
			};

			assert_eq!(filter(UrlFilter::EventsWithUrl).matches(&event), expected, "{content}");
			assert_eq!(
				filter(UrlFilter::EventsWithoutUrl).matches(&event),
				!expected,
				"{content}"
			);
		}
	}

	fn message(content: &Value) -> PduEvent {
		serde_json::from_value(json!({
			"event_id": event_id!("$event:localhost"),
			"room_id": room_id!("!room:localhost"),
			"sender": user_id!("@alice:localhost"),
			"type": "m.room.message",
			"origin_server_ts": 1,
			"depth": 1,
			"auth_events": [],
			"prev_events": [],
			"hashes": { "sha256": "" },
			"content": content,
		}))
		.expect("test event parses")
	}
}
