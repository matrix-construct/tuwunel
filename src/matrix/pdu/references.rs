//! Event references in `prev_events` and `auth_events`.
//!
//! Room versions 1 and 2 reference an event as `[event_id, {"sha256": hash}]`,
//! later versions by its ID alone. Events are stored as they were signed, but
//! earlier releases kept bare IDs in every version, so a stored event can hold
//! either.

#[cfg(test)]
mod tests;

use std::{fmt, iter::from_fn, marker::PhantomData};

use ruma::{
	CanonicalJsonObject, CanonicalJsonValue, EventId, OwnedEventId, RoomVersionId,
	signatures::reference_hash,
};
use serde::{
	Deserialize, Deserializer,
	de::{self, Error as _, IgnoredAny, SeqAccess, Visitor},
};
use smallvec::{Array, SmallVec};
use tuwunel_core::Result;

use super::into_outgoing_federation;
use crate::room_version::rules as room_version_rules;

struct References<A>(PhantomData<A>);

struct Reference(OwnedEventId);

struct ReferenceVisitor;

/// The event IDs of a `prev_events` or `auth_events` value, in either form.
///
/// A value that is absent or not an array yields none, and an item without an
/// ID is passed over.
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

/// Builds the room version 1 and 2 reference to a stored event.
///
/// The hash covers the event's federation form, the one other servers have.
/// Without the event, it is left empty.
pub fn legacy_reference(
	event_id: &EventId,
	event: Option<CanonicalJsonObject>,
	room_version: &RoomVersionId,
) -> Result<CanonicalJsonValue> {
	let rules = room_version_rules(room_version)?;
	let hash = event
		.map(|event| into_outgoing_federation(event, room_version))
		.map(|event| reference_hash(&event, &rules))
		.transpose()?
		.unwrap_or_default();

	let hashes = CanonicalJsonValue::Object([("sha256".into(), hash.into())].into());

	Ok(vec![event_id.as_str().into(), hashes].into())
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

impl<'de, A: Array<Item = OwnedEventId>> Visitor<'de> for References<A> {
	type Value = SmallVec<A>;

	fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str("an array of event references")
	}

	fn visit_seq<S: SeqAccess<'de>>(self, mut seq: S) -> Result<Self::Value, S::Error> {
		from_fn(|| seq.next_element().transpose())
			.map(|reference| reference.map(|Reference(event_id)| event_id))
			.collect()
	}
}

impl<'de> Deserialize<'de> for Reference {
	fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
		deserializer.deserialize_any(ReferenceVisitor)
	}
}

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
			.ok_or_else(|| S::Error::invalid_length(0, &self))?;

		while pair.next_element::<IgnoredAny>()?.is_some() {}

		Ok(Reference(event_id))
	}
}
