//! Event references in `prev_events` and `auth_events`.
//!
//! Room versions 1 and 2 reference an event as `[event_id, {"sha256": hash}]`,
//! later versions by its ID alone. This server stores bare IDs for every
//! version, while an importer keeps the signed form, so a stored event can hold
//! either.

#[cfg(test)]
mod tests;

use std::{fmt, marker::PhantomData};

use ruma::{CanonicalJsonValue, OwnedEventId};
use serde::{
	Deserialize, Deserializer,
	de::{self, IgnoredAny, SeqAccess, Visitor},
};
use smallvec::{Array, SmallVec};

/// The event IDs of a `prev_events` or `auth_events` value, in either form.
pub fn reference_ids(value: Option<&CanonicalJsonValue>) -> impl Iterator<Item = &str> {
	value
		.and_then(CanonicalJsonValue::as_array)
		.into_iter()
		.flatten()
		.filter_map(|reference| match reference {
			| CanonicalJsonValue::String(event_id) => Some(event_id.as_str()),
			| CanonicalJsonValue::Array(pair) => pair.first()?.as_str(),
			| _ => None,
		})
}

/// Deserializes event references in either form into their event IDs.
///
/// For the `prev_events` and `auth_events` of any struct read from a stored PDU.
pub fn deserialize<'de, D, A>(deserializer: D) -> Result<SmallVec<A>, D::Error>
where
	D: Deserializer<'de>,
	A: Array<Item = OwnedEventId>,
{
	deserializer.deserialize_seq(References(PhantomData))
}

struct References<A>(PhantomData<A>);

impl<'de, A: Array<Item = OwnedEventId>> Visitor<'de> for References<A> {
	type Value = SmallVec<A>;

	fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str("an array of event references")
	}

	fn visit_seq<S: SeqAccess<'de>>(self, mut seq: S) -> Result<Self::Value, S::Error> {
		let mut event_ids = SmallVec::new();
		while let Some(Reference(event_id)) = seq.next_element()? {
			event_ids.push(event_id);
		}

		Ok(event_ids)
	}
}

struct Reference(OwnedEventId);

impl<'de> Deserialize<'de> for Reference {
	fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
		deserializer.deserialize_any(ReferenceVisitor)
	}
}

struct ReferenceVisitor;

impl<'de> Visitor<'de> for ReferenceVisitor {
	type Value = Reference;

	fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str("an event ID or an [event ID, hashes] pair")
	}

	fn visit_str<E: de::Error>(self, event_id: &str) -> Result<Reference, E> {
		OwnedEventId::try_from(event_id)
			.map(Reference)
			.map_err(E::custom)
	}

	fn visit_seq<S: SeqAccess<'de>>(self, mut pair: S) -> Result<Reference, S::Error> {
		let event_id = pair
			.next_element()?
			.ok_or_else(|| de::Error::invalid_length(0, &self))?;

		while pair.next_element::<IgnoredAny>()?.is_some() {}

		Ok(Reference(event_id))
	}
}
