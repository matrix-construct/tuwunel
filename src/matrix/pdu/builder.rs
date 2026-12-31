use std::{collections::BTreeMap, fmt};

use ruma::{
	EventId, MilliSecondsSinceUnixEpoch, OwnedEventId,
	events::{
		MessageLikeEventContent, StateEventContent, TimelineEventType,
		room::redaction::RoomRedactionEventContent,
	},
};
use serde::Deserialize;
use serde_json::value::{RawValue as RawJsonValue, to_raw_value};
use tuwunel_core::implement;

use super::{Content, StateKey, Sticky};

/// Collects the initial fields needed to build and append a PDU.
///
/// The timeline service supplies event graph fields, sender data, and hashes
/// after this value is created. Constructors serialize typed Ruma event
/// content.
#[derive(Clone, Deserialize)]
pub struct Builder {
	/// Matrix event type for the new PDU.
	///
	/// Typed constructors derive this value from the supplied event content.
	#[serde(rename = "type")]
	pub event_type: TimelineEventType,

	/// Raw canonical content for the new event.
	///
	/// The builder retains encoded content until the PDU is assembled and
	/// signed.
	pub content: Content,

	/// Unsigned metadata to include with the new event.
	///
	/// Typical values include local transaction IDs and prior-state metadata.
	pub unsigned: Option<BTreeMap<String, serde_json::Value>>,

	/// State key for a state event.
	///
	/// A missing key identifies a message-like timeline event.
	pub state_key: Option<StateKey>,

	/// Event ID targeted by a redaction.
	///
	/// The value becomes the legacy top-level `redacts` field.
	/// [`Self::redaction`] names the same target in the encoded content.
	pub redacts: Option<OwnedEventId>,

	/// Overrides the event timestamp for appservice messaging.
	///
	/// An absent value uses the current time when the PDU is built. Ordinary
	/// callers should leave this field unset.
	pub timestamp: Option<MilliSecondsSinceUnixEpoch>,

	/// MSC4354 sticky object for the new event.
	///
	/// Callers bound the duration to an hour before setting it, so every
	/// client reading the event treats it as sticky.
	#[serde(default)]
	pub sticky: Option<Sticky>,
}

impl Default for Builder {
	fn default() -> Self {
		Self {
			event_type: "m.room.message".into(),
			content: Box::<RawJsonValue>::default().into(),
			unsigned: None,
			state_key: None,
			redacts: None,
			timestamp: None,
			sticky: None,
		}
	}
}

impl Builder {
	/// Builds a state-event template from typed event content.
	///
	/// The content's event type and supplied state key populate the
	/// corresponding builder fields. Remaining optional fields use their
	/// defaults.
	///
	/// # Panics
	///
	/// Panics if the event content cannot be serialized as raw JSON.
	pub fn state<S, T>(state_key: S, content: &T) -> Self
	where
		T: StateEventContent,
		S: Into<StateKey>,
	{
		Self {
			event_type: content.event_type().into(),
			content: to_raw_value(content)
				.map(Into::into)
				.expect("Builder failed to serialize state event content to RawValue"),
			state_key: Some(state_key.into()),
			..Self::default()
		}
	}

	/// Builds a message-like event template from typed event content.
	///
	/// The content's event type populates the builder and the state key remains
	/// absent. Remaining optional fields use their defaults.
	///
	/// # Panics
	///
	/// Panics if the event content cannot be serialized as raw JSON.
	pub fn timeline<T>(content: &T) -> Self
	where
		T: MessageLikeEventContent,
	{
		Self {
			event_type: content.event_type().into(),
			content: to_raw_value(content)
				.map(Into::into)
				.expect("Builder failed to serialize timeline event content to RawValue"),
			..Self::default()
		}
	}
}

/// Builds a redaction of `target`, named at the top level and in the
/// content.
///
/// Room versions before 11 read the target from the top level and later ones
/// from the content, and a client may read either in any version.
///
/// # Panics
///
/// Panics if the event content cannot be serialized as raw JSON.
#[implement(Builder)]
#[must_use]
pub fn redaction(target: &EventId, reason: Option<String>) -> Self {
	let redacts = || Some(target.to_owned());

	Self {
		redacts: redacts(),
		..Self::timeline(&RoomRedactionEventContent { redacts: redacts(), reason })
	}
}

impl fmt::Debug for Builder {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		let mut d = f.debug_struct("Builder");

		d.field("type", &self.event_type);

		if let Some(state_key) = self.state_key.as_ref() {
			d.field("state_key", state_key);
		}

		if let Some(redacts) = self.redacts.as_ref() {
			d.field("redacts", redacts);
		}

		if let Some(timestamp) = self.timestamp.as_ref() {
			d.field("ts", timestamp);
		}

		if let Some(sticky) = self.sticky.as_ref() {
			d.field("sticky", sticky);
		}

		if let Some(unsigned) = self.unsigned.as_ref() {
			d.field("unsigned", unsigned);
		}

		d.field("content", &self.content);

		d.finish()
	}
}
