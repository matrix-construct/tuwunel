//! Transaction bodies that are not canonical JSON, read item by item.
//!
//! A sender retries a refused transaction, so one item that cannot be parsed
//! would otherwise hold back everything sent beside it.

use std::{
	collections::BTreeMap,
	fmt::{self, Formatter},
	iter::from_fn,
};

use ruma::{CanonicalJsonName, CanonicalJsonValue};
use serde::{
	Deserialize, Deserializer, Serialize,
	de::{MapAccess, Visitor},
};
use serde_json::{from_slice, from_str, value::RawValue as RawJsonValue};
use tuwunel_core::{Err, Result, implement};
use tuwunel_service::sending::{EDU_LIMIT, PDU_LIMIT};

use crate::router::args::require_json;

/// A transaction body whose items were each parsed alone.
///
/// It serializes to the text the sender's signature covers. That is canonical
/// JSON, except that an item which cannot be parsed keeps the text it came in.
#[derive(Serialize)]
#[serde(transparent)]
pub(super) struct Transaction<'a>(BTreeMap<CanonicalJsonName, Field<'a>>);

#[derive(Serialize)]
#[serde(untagged)]
enum Field<'a> {
	Items(Vec<Item<'a>>),
	Value(CanonicalJsonValue),
}

#[derive(Serialize)]
#[serde(untagged)]
enum Item<'a> {
	Parsed(CanonicalJsonValue),
	Quoted(&'a RawJsonValue),
}

struct Fields;

/// Parses a transaction body, setting aside the items that cannot be parsed.
///
/// Every field but the two item lists must be canonical JSON. The limits on the
/// lists hold for what was sent, so an item set aside counts toward them.
#[implement(Transaction, generics = "<'a>", params = "<'a>")]
pub(super) fn parse(body: &'a [u8]) -> Result<Self> {
	let transaction: Self = from_slice(body).or_else(|_| {
		require_json(body)?;

		Err!(Request(BadJson("Request body is not canonical JSON.")))
	})?;

	for (name, limit) in [("pdus", PDU_LIMIT), ("edus", EDU_LIMIT)] {
		if transaction.len(name) > limit {
			return Err!(Request(Forbidden(
				"Not allowed to send more than {limit} {name} in one transaction"
			)));
		}
	}

	Ok(transaction)
}

#[implement(Transaction, params = "<'_>")]
fn len(&self, name: &str) -> usize {
	match self.0.get(name) {
		| Some(Field::Items(items)) => items.len(),
		| Some(Field::Value(_)) | None => 0,
	}
}

/// Counts the items that could not be parsed.
///
/// The signature covers them too, so a count means little before it is checked.
#[implement(Transaction, params = "<'_>")]
pub(super) fn quoted(&self) -> usize {
	self.0
		.values()
		.filter_map(|field| match field {
			| Field::Items(items) => Some(items),
			| Field::Value(_) => None,
		})
		.flatten()
		.filter(|item| matches!(item, Item::Quoted(_)))
		.count()
}

/// Drops the items that could not be parsed, which leaves canonical JSON.
///
/// The signature covers the dropped items, so it is checked before this.
#[implement(Transaction, params = "<'_>")]
pub(super) fn without_quoted(mut self) -> Self {
	self.0
		.values_mut()
		.filter_map(|field| match field {
			| Field::Items(items) => Some(items),
			| Field::Value(_) => None,
		})
		.for_each(|items| items.retain(|item| matches!(item, Item::Parsed(_))));

	self
}

impl<'de> Deserialize<'de> for Transaction<'de> {
	fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
		deserializer.deserialize_map(Fields).map(Self)
	}
}

impl<'de> Visitor<'de> for Fields {
	type Value = BTreeMap<CanonicalJsonName, Field<'de>>;

	fn expecting(&self, f: &mut Formatter<'_>) -> fmt::Result { f.write_str("a transaction") }

	/// Reads every field, and keeps the last value of one that is repeated.
	///
	/// The values it replaces are parsed too, since malformed JSON refuses the
	/// body wherever it sits outside an item. A collected map promises no
	/// particular value of a repeated key, so each is inserted.
	fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
		from_fn(|| next_field(&mut map).transpose()).try_fold(
			BTreeMap::new(),
			|mut fields, field| {
				let (name, field) = field?;

				fields.insert(name, field);
				Ok(fields)
			},
		)
	}
}

fn next_field<'de, A: MapAccess<'de>>(
	map: &mut A,
) -> Result<Option<(CanonicalJsonName, Field<'de>)>, A::Error> {
	let Some(name) = map.next_key::<CanonicalJsonName>()? else {
		return Ok(None);
	};

	let field = match name.as_str() {
		| "pdus" | "edus" => map.next_value().map(Field::Items)?,
		| _ => map.next_value().map(Field::Value)?,
	};

	Ok(Some((name, field)))
}

impl<'de> Deserialize<'de> for Item<'de> {
	fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
		let text = <&RawJsonValue>::deserialize(deserializer)?;
		let item = from_str(text.get())
			.map(Self::Parsed)
			.unwrap_or(Self::Quoted(text));

		Ok(item)
	}
}

#[cfg(test)]
mod tests {
	use ruma::api::error::ErrorKind;
	use serde_json::to_string;

	use super::Transaction;

	#[test]
	fn signed_text_quotes_what_cannot_be_parsed() {
		let body = r#"{ "pdus": [{"b": 2, "a": 1}, { "b" : 1.50, "a":1}], "origin":"o" }"#;
		let transaction = Transaction::parse(body.as_bytes()).unwrap();

		assert_eq!(
			to_string(&transaction).unwrap(),
			r#"{"origin":"o","pdus":[{"a":1,"b":2},{ "b" : 1.50, "a":1}]}"#
		);

		assert_eq!(transaction.quoted(), 1);
		assert_eq!(kept(transaction), r#"{"origin":"o","pdus":[{"a":1,"b":2}]}"#);
	}

	#[test]
	fn repeated_field_keeps_its_last_value() {
		let body = r#"{"pdus":[1],"pd\u0075s":[2,0.5]}"#;
		let transaction = Transaction::parse(body.as_bytes()).unwrap();

		assert_eq!(to_string(&transaction).unwrap(), r#"{"pdus":[2,0.5]}"#);
		assert_eq!(kept(transaction), r#"{"pdus":[2]}"#);
	}

	#[test]
	fn only_an_item_may_be_malformed() {
		let refused = [
			(r#"{"edus":[],"x":0.5}"#, ErrorKind::BadJson),
			(r#"{"pdus":{"n":0.5}}"#, ErrorKind::BadJson),
			("[0.5]", ErrorKind::BadJson),
			("[", ErrorKind::NotJson),
			("{", ErrorKind::NotJson),
			(r#"{"x":"\ud800","x":1,"pdus":[0.5]}"#, ErrorKind::NotJson),
			(r#"{"pdus":[{]}"#, ErrorKind::NotJson),
			(" ", ErrorKind::NotJson),
		];

		for (body, kind) in refused {
			assert_eq!(refusal(body), kind, "{body}");
		}
	}

	#[test]
	fn quoted_items_count_toward_the_limits() {
		for (name, limit) in [("pdus", 50), ("edus", 100)] {
			let body = |good: usize| format!(r#"{{"{name}":[{}0.5]}}"#, "1,".repeat(good));
			let (fits, exceeds) = (body(limit - 1), body(limit));

			assert!(Transaction::parse(fits.as_bytes()).is_ok(), "{name}");
			assert_eq!(refusal(&exceeds), ErrorKind::Forbidden, "{name}");
		}
	}

	#[test]
	fn deep_item_is_quoted() {
		let deep = format!("{}{}", "[".repeat(100_000), "]".repeat(100_000));
		let body = format!(r#"{{"edus":[{deep},1]}}"#);
		let transaction = Transaction::parse(body.as_bytes()).unwrap();

		assert_eq!(to_string(&transaction).unwrap(), body);
		assert_eq!(kept(transaction), r#"{"edus":[1]}"#);
	}

	fn refusal(body: &str) -> ErrorKind {
		Transaction::parse(body.as_bytes())
			.err()
			.expect("the body is refused")
			.kind()
	}

	fn kept(transaction: Transaction<'_>) -> String {
		to_string(&transaction.without_quoted()).unwrap()
	}
}
