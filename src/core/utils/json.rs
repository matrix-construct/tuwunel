//! Serialization helpers for raw and canonical JSON values.
//!
//! The conversion functions bridge Serde values to Ruma's raw and canonical
//! representations. A generic deserializer adapts string-backed fields to types
//! implementing `FromStr`, and a lenient one reads a boolean that may arrive
//! spelled as a string. An object-only reader refuses the arrays Serde would
//! take, and an empty-object test and a key prefilter read raw JSON without
//! parsing it.

use std::{borrow::Cow, fmt, io, marker::PhantomData, str::FromStr};

use ruma::{
	CanonicalJsonError, CanonicalJsonObject, canonical_json::try_from_json_map, serde::Raw,
};
use serde::{Deserialize, Deserializer, Serialize, de::IgnoredAny};
use serde_json::value::RawValue as RawJsonValue;

use crate::{Result, utils::BoolExt};

/// An `io::Write` sink that counts bytes without buffering them.
#[derive(Default)]
struct Counter(usize);

/// A boolean as a loosely typed source may spell it.
#[derive(Deserialize)]
#[serde(untagged)]
enum LenientBool<'a> {
	Bool(bool),
	Str(#[serde(borrow)] Cow<'a, str>),
	Other(IgnoredAny),
}

/// Serializes a value into Ruma's raw JSON representation.
///
/// The input is first converted to a `serde_json::Value`, then stored as
/// `Raw<U>` without deserializing `U`. Serialization or JSON conversion
/// failures are returned.
pub fn to_raw<T: Serialize, U>(input: T) -> Result<Raw<U>> {
	Ok(serde_json::from_value(serde_json::to_value(input)?)?)
}

/// Serializes a value straight into raw JSON labeled as `U`.
///
/// The value is encoded as its own shape, then relabeled by reference, since
/// `Raw<T, N>` has one layout for every phantom `T` at a fixed `N`. No
/// intermediate tree is built, and JSON within the inline budget stays off the
/// heap. Callers must ensure that the serialized JSON is valid for `U`.
#[inline]
pub fn raw_as<T, U, const N: usize>(value: &T) -> Result<Raw<U, N>>
where
	T: Serialize,
{
	Raw::new(value)
		.map(|raw: Raw<T, N>| raw.cast_ref_unchecked().clone())
		.map_err(Into::into)
}

/// Reads the fields of `T` from JSON that must be an object.
///
/// A derived struct also takes an array's items by position, so an array would
/// otherwise pass for the object it is not. Anything that does not parse is
/// `None` too.
#[must_use]
pub fn object_from_str<'de, T>(json: &'de str) -> Option<T>
where
	T: Deserialize<'de>,
{
	json.starts_with('{')
		.and_then(|| serde_json::from_str(json).ok())
}

/// Converts a serializable value into a canonical JSON object.
///
/// The value must serialize to a JSON object. Serialization errors, non-object
/// values, and data outside canonical JSON's representation are returned as
/// `CanonicalJsonError`.
pub fn to_canonical_object<T: Serialize>(
	value: T,
) -> Result<CanonicalJsonObject, CanonicalJsonError> {
	use CanonicalJsonError::SerDe;
	use serde::ser::Error;

	match serde_json::to_value(value).map_err(SerDe)? {
		| serde_json::Value::Object(map) => try_from_json_map(map),
		| _ => Err(SerDe(serde_json::Error::custom("Value must be an object"))),
	}
}

/// Reports whether JSON text may contain one of `keys`, without parsing it.
///
/// `false` is certain, so a caller can skip a parse. `true` also covers a key's
/// text inside a value, and any text with an escape.
#[inline]
#[must_use]
pub fn may_contain_key(json: &str, keys: &[&str]) -> bool {
	// A backslash can hide a key from the literal search.
	keys.iter().any(|key| json.contains(key)) || json.contains('\\')
}

/// Measures the length of a value's JSON serialization.
///
/// The value is written to a sink that counts bytes rather than retaining
/// them, so the length costs no buffer. Serialization failures are returned.
pub fn serialized_len<T: Serialize>(value: &T) -> Result<usize> {
	let mut counter = Counter::default();

	serde_json::to_writer(&mut counter, value)?;

	Ok(counter.0)
}

impl io::Write for Counter {
	fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
		self.0 = self.0.saturating_add(buf.len());

		Ok(buf.len())
	}

	fn flush(&mut self) -> io::Result<()> { Ok(()) }
}

/// Whether raw JSON is an object with no members.
///
/// Raw JSON is valid by construction, so an object holding nothing but
/// whitespace between its braces is the empty one, and the test parses nothing.
#[must_use]
pub fn is_empty_object(json: &RawJsonValue) -> bool {
	json.get()
		.trim_ascii()
		.strip_prefix('{')
		.and_then(|members| members.strip_suffix('}'))
		.is_some_and(|members| members.trim_ascii().is_empty())
}

/// Deserializes a string and parses it through `FromStr`.
///
/// Only string input is accepted. Parse failures become custom deserialization
/// errors using their `Display` messages.
pub fn deserialize_from_str<'de, D, T, E>(deserializer: D) -> Result<T, D::Error>
where
	D: Deserializer<'de>,
	T: FromStr<Err = E>,
	E: fmt::Display,
{
	struct Visitor<T: FromStr<Err = E>, E>(PhantomData<T>);

	impl<T, Err> serde::de::Visitor<'_> for Visitor<T, Err>
	where
		T: FromStr<Err = Err>,
		Err: fmt::Display,
	{
		type Value = T;

		fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
			write!(formatter, "a parsable string")
		}

		fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
		where
			E: serde::de::Error,
		{
			v.parse().map_err(serde::de::Error::custom)
		}
	}

	deserializer.deserialize_str(Visitor(PhantomData))
}

/// Deserializes an optional boolean that may arrive spelled as a string.
///
/// Null reads as `None`. A boolean reads as itself and a string as `true` only
/// when it spells true in any letter case; every other value reads as `false`,
/// so a malformed value neither passes for true nor fails the enclosing value.
pub fn deserialize_lenient_bool<'de, D>(deserializer: D) -> Result<Option<bool>, D::Error>
where
	D: Deserializer<'de>,
{
	Deserialize::deserialize(deserializer)
		.map(|value: Option<LenientBool<'_>>| value.map(bool::from))
}

impl From<LenientBool<'_>> for bool {
	fn from(value: LenientBool<'_>) -> Self {
		match value {
			| LenientBool::Bool(value) => value,
			| LenientBool::Str(value) => value.eq_ignore_ascii_case("true"),
			| LenientBool::Other(_) => false,
		}
	}
}
