//! Event access, conversion, filtering, and state-key utilities.
//!
//! The module defines the common event trait and adapters for client and
//! federation representations. It also exposes helpers for inspecting event
//! data.

mod content;
mod filter;
mod format;
mod id;
mod msgtype;
mod redact;
mod relation;
pub mod state_key;
mod sticky;
mod type_ext;
mod unsigned;

use std::fmt::Debug;

use ruma::{
	CanonicalJsonObject, EventId, MilliSecondsSinceUnixEpoch, OwnedEventId, RoomId, UserId,
	events::{
		AnySyncMessageLikeEvent, AnySyncTimelineEvent, TimelineEventType,
		room::member::MembershipState,
	},
	room_version_rules::RoomVersionRules,
	serde::Raw,
};
use serde::Deserialize;
use serde_json::{Value as JsonValue, value::RawValue as RawJsonValue};
use tuwunel_core::{Result, utils, utils::BoolExt};

pub(crate) use self::sticky::deserialize_lenient as deserialize_sticky;
pub use self::{
	filter::{Matches, trim_event_fields},
	format::{Owned, Ref},
	id::*,
	msgtype::{MESSAGE_TYPE, MsgType, check_message_content},
	redact::RedactionTarget,
	relation::RelationTypeEqual,
	state_key::{StateKey, TypeStateKey},
	sticky::{
		STICKY_DURATION_MAX, STICKY_KEY, STICKY_TTL_KEY, STICKY_TTL_UNSTABLE_KEY,
		STICKY_UNSTABLE_KEY, Sticky,
	},
	type_ext::TypeExt,
};
use self::{
	format::{to_push_format, to_sync_message_like_without_unsigned},
	msgtype::content_msgtype,
	relation::has_rel_type,
	sticky::{event_remaining, event_until},
};
use super::pdu::Pdu;

#[derive(Deserialize)]
struct MemberContent {
	membership: MembershipState,
}

/// Abstraction of a PDU so users can have their own PDU types.
pub trait Event: Clone + Debug + Send + Sync {
	/// Checks whether this event has both the requested type and state key.
	///
	/// Message-like events never match because their state key is absent. The
	/// comparison does not inspect event content.
	#[inline]
	fn is_type_and_state_key(&self, kind: &TimelineEventType, state_key: &str) -> bool {
		self.kind() == kind && self.state_key() == Some(state_key)
	}

	/// Returns the user a member event targets, named by its state key.
	///
	/// Any other event yields `None`, as does a state key that is no user ID.
	#[inline]
	fn member_target(&self) -> Option<&UserId> {
		self.state_key()
			.filter(|_| *self.kind() == TimelineEventType::RoomMember)
			.and_then(|key| <&UserId>::try_from(key).ok())
	}

	/// The membership this event sets for a user, when it is that user's own
	/// member event.
	///
	/// Any other event yields `None`, as does member content whose `membership`
	/// does not parse. Only that one field is deserialized.
	#[inline]
	fn membership_for(&self, user_id: &UserId) -> Option<MembershipState>
	where
		Self: Sized,
	{
		self.is_type_and_state_key(&TimelineEventType::RoomMember, user_id.as_str())
			.and_then(|| self.get_content().ok())
			.map(|content: MemberContent| content.membership)
	}

	/// Serialize into a Ruma JSON format, consuming.
	#[inline]
	fn into_format<T>(self) -> T
	where
		T: From<Owned<Self>>,
		Self: Sized,
	{
		Owned(self, None).into()
	}

	/// Serialize into a Ruma JSON format
	#[inline]
	fn to_format<'a, T>(&'a self) -> T
	where
		T: From<Ref<'a, Self>>,
		Self: Sized + 'a,
	{
		Ref(self, None).into()
	}

	/// Serialize into a Ruma JSON format, consuming, with MSC4354 stickiness
	/// judged at `now`.
	///
	/// A response that selected sticky events at `now` formats them at the same
	/// instant, so none it selected goes out without its remaining time.
	#[inline]
	fn into_format_at<T>(self, now: u64) -> T
	where
		T: From<Owned<Self>>,
		Self: Sized,
	{
		Owned(self, Some(now)).into()
	}

	/// Serialize into a Ruma JSON format, with MSC4354 stickiness judged at
	/// `now`.
	///
	/// A response that selected sticky events at `now` formats them at the same
	/// instant, so none it selected goes out without its remaining time.
	#[inline]
	fn to_format_at<'a, T>(&'a self, now: u64) -> T
	where
		T: From<Ref<'a, Self>>,
		Self: Sized + 'a,
	{
		Ref(self, Some(now)).into()
	}

	/// The instant, in milliseconds since the epoch, at which this event stops
	/// being sticky, or `None` when it is not sticky at `now` (MSC4354).
	///
	/// Stickiness runs from the event's own timestamp for at most an hour. An
	/// event dated more than five minutes past `now` is not sticky, so a forged
	/// timestamp gains no more than that.
	#[inline]
	fn sticky_until(&self, now: u64) -> Option<u64>
	where
		Self: Sized,
	{
		event_until(self, now)
	}

	/// The milliseconds this event stays sticky past `now`, as served to
	/// clients, or `None` when it is not sticky (MSC4354).
	///
	/// The value is the server's own remaining time, bounded by an hour, and is
	/// never zero.
	#[inline]
	fn sticky_remaining(&self, now: u64) -> Option<u64>
	where
		Self: Sized,
	{
		event_remaining(self, now)
	}

	/// Serializes a borrowed sync message-like event without unsigned data.
	///
	/// This is suitable for persisted event embeddings whose shared copy must
	/// never retain sender-specific unsigned metadata.
	#[inline]
	fn to_sync_message_like_without_unsigned(&self) -> Raw<AnySyncMessageLikeEvent>
	where
		Self: Sized,
	{
		to_sync_message_like_without_unsigned(self)
	}

	/// Serializes the event as push rule conditions evaluate it.
	///
	/// Push rules evaluate the sync timeline form without the unsigned fields
	/// private to the event's sender, whoever owns the rule.
	#[inline]
	fn to_push_format(&self) -> Raw<AnySyncTimelineEvent>
	where
		Self: Sized,
	{
		to_push_format(self)
	}

	/// Checks an unsigned-data property with a caller-supplied predicate.
	///
	/// The method returns false when the property is absent or the predicate
	/// rejects its value. Missing or malformed unsigned data is treated as
	/// empty.
	#[inline]
	fn contains_unsigned_property<T>(&self, property: &str, is_type: T) -> bool
	where
		T: FnOnce(&JsonValue) -> bool,
		Self: Sized,
	{
		unsigned::contains_unsigned_property::<T, _>(self, property, is_type)
	}

	/// Deserializes one property from the event's unsigned data.
	///
	/// A missing property or malformed unsigned data is reported as not found.
	/// A value of the wrong type fails deserialization.
	#[inline]
	fn get_unsigned_property<T>(&self, property: &str) -> Result<T>
	where
		T: for<'de> Deserialize<'de>,
		Self: Sized,
	{
		unsigned::get_unsigned_property::<T, _>(self, property)
	}

	/// Deserializes the event's unsigned data as a JSON value.
	///
	/// Missing or malformed unsigned data produces JSON null. Use
	/// `get_unsigned` when the distinction must be preserved.
	#[inline]
	fn get_unsigned_as_value(&self) -> JsonValue
	where
		Self: Sized,
	{
		unsigned::get_unsigned_as_value(self)
	}

	/// Deserializes the complete unsigned-data object into a requested type.
	///
	/// Missing unsigned data is reported as not found. Invalid JSON or a type
	/// mismatch fails deserialization.
	#[inline]
	fn get_unsigned<T>(&self) -> Result<T>
	where
		T: for<'de> Deserialize<'de>,
		Self: Sized,
	{
		unsigned::get_unsigned::<T, _>(self)
	}

	/// Deserializes event content as an untyped JSON value.
	///
	/// The returned value owns its data and can be inspected without borrowing
	/// the event. Typed consumers should prefer `get_content`.
	///
	/// # Panics
	///
	/// Panics when the stored content is not valid JSON.
	#[inline]
	fn get_content_as_value(&self) -> JsonValue
	where
		Self: Sized,
	{
		content::as_value(self)
	}

	/// Deserializes event content into a requested type.
	///
	/// The target type determines which event-content shape is accepted.
	/// Invalid JSON or a mismatched target type produces a bad-JSON result.
	#[inline]
	fn get_content<T>(&self) -> Result<T>
	where
		for<'de> T: Deserialize<'de>,
		Self: Sized,
	{
		content::get::<T, _>(self)
	}

	/// Reads the `msgtype` of this event's message content.
	///
	/// Only that one field is deserialized, and the event type is not checked.
	/// Content with no readable `msgtype` returns `None`.
	#[inline]
	fn msgtype(&self) -> Option<MsgType>
	where
		Self: Sized,
	{
		content_msgtype(self)
	}

	/// Reports whether this event is itself the child of a relation.
	///
	/// Its content's `m.relates_to` names a non-null `rel_type`, which a thread
	/// may not root on (MSC3440); a plain reply is no child. Content whose
	/// relation cannot be read counts as one.
	#[inline]
	fn is_relation_child(&self) -> bool
	where
		Self: Sized,
	{
		has_rel_type(self)
	}

	/// Resolves the event ID targeted by a redaction event.
	///
	/// The selected room rules determine whether the ID is read from event
	/// content or the top-level `redacts` field. Non-redaction events and
	/// malformed content return `None`.
	#[inline]
	fn redacts_id(&self, room_rules: &RoomVersionRules) -> Option<OwnedEventId>
	where
		Self: Sized,
	{
		redact::redacts_id(self, room_rules)
	}

	/// Reports whether the event carries redaction metadata.
	///
	/// Redaction is recognized by the presence of `unsigned.redacted_because`.
	/// Missing or malformed unsigned data is treated as not redacted.
	#[inline]
	fn is_redacted(&self) -> bool
	where
		Self: Sized,
	{
		redact::is_redacted(self)
	}

	/// Consumes the event and serializes its PDU as a canonical JSON object.
	///
	/// Implementations first convert the event to the common `Pdu`
	/// representation. The resulting object preserves the stored event fields.
	///
	/// # Panics
	///
	/// Panics if the PDU cannot be serialized as a canonical JSON object.
	#[inline]
	fn into_canonical_object(self) -> CanonicalJsonObject
	where
		Self: Sized,
	{
		utils::to_canonical_object(self.into_pdu()).expect("failed to create Value::Object")
	}

	/// Serializes the event's PDU as an owned canonical JSON object.
	///
	/// The event remains available after conversion. The resulting object
	/// preserves the stored event fields.
	///
	/// # Panics
	///
	/// Panics if the PDU cannot be serialized as a canonical JSON object.
	#[inline]
	fn to_canonical_object(&self) -> CanonicalJsonObject {
		utils::to_canonical_object(self.as_pdu()).expect("failed to create Value::Object")
	}

	/// Consumes the event and serializes its PDU as a JSON value.
	///
	/// Implementations first convert the event to the common `Pdu`
	/// representation. The returned value is an owned JSON object.
	///
	/// # Panics
	///
	/// Panics if the PDU cannot be serialized as JSON.
	#[inline]
	fn into_value(self) -> JsonValue
	where
		Self: Sized,
	{
		serde_json::to_value(self.into_pdu()).expect("failed to create JSON Value")
	}

	/// Serializes the event's PDU as an owned JSON value.
	///
	/// The event remains available after conversion. The returned value is an
	/// owned JSON object.
	///
	/// # Panics
	///
	/// Panics if the PDU cannot be serialized as JSON.
	#[inline]
	fn to_value(&self) -> JsonValue {
		serde_json::to_value(self.as_pdu()).expect("failed to create JSON Value")
	}

	/// Returns mutable access to the common PDU representation.
	///
	/// Implementations backed by a mutable `Pdu` override this method. The
	/// default implementation marks mutable conversion as unsupported.
	///
	/// # Panics
	///
	/// Panics when the implementation does not provide mutable PDU access.
	#[inline]
	fn as_mut_pdu(&mut self) -> &mut Pdu { unimplemented!("not a mutable Pdu") }

	/// Borrows the event as the common PDU representation.
	///
	/// Implementations may return their underlying PDU directly or a borrowed
	/// PDU representation with the same event data.
	fn as_pdu(&self) -> &Pdu;

	/// Converts the event into an owned common PDU representation.
	///
	/// Owned implementations can move their PDU. Borrowed implementations clone
	/// the PDU so the returned value owns every field.
	fn into_pdu(self) -> Pdu;

	/// Reports whether consuming conversion can move an owned PDU.
	///
	/// A false result indicates that `into_pdu` must clone borrowed event data.
	/// The value can help callers choose a conversion path.
	fn is_owned(&self) -> bool;

	//
	// Canonical properties
	//

	/// All the authenticating events for this event.
	fn auth_events(&self) -> impl DoubleEndedIterator<Item = &EventId> + Clone + Send + '_;

	/// All the authenticating events for this event.
	fn auth_events_into(
		self,
	) -> impl IntoIterator<IntoIter = impl Iterator<Item = OwnedEventId>> + Send;

	/// The event's content.
	fn content(&self) -> &RawJsonValue;

	/// The `EventId` of this event.
	fn event_id(&self) -> &EventId;

	/// The time of creation on the originating server.
	fn origin_server_ts(&self) -> MilliSecondsSinceUnixEpoch;

	/// The events before this event.
	fn prev_events(&self) -> impl DoubleEndedIterator<Item = &EventId> + Clone + Send + '_;

	/// If this event is a redaction event this is the event it redacts.
	fn redacts(&self) -> Option<&EventId>;

	/// see: <https://spec.matrix.org/v1.14/rooms/v11/#rejected-events>
	fn rejected(&self) -> bool;

	/// The `RoomId` of this event.
	fn room_id(&self) -> &RoomId;

	/// The `UserId` of this event.
	fn sender(&self) -> &UserId;

	/// The state key for this event.
	fn state_key(&self) -> Option<&str>;

	/// The event type.
	fn kind(&self) -> &TimelineEventType;

	/// Metadata container; peer-trusted only.
	fn unsigned(&self) -> Option<&RawJsonValue>;

	/// The event's `sticky` object (MSC4354), under whichever name it carries.
	///
	/// Where an event carries both, the released name wins unless its object is
	/// malformed.
	///
	/// The object alone says nothing about whether the event is still sticky;
	/// `sticky_until` and `sticky_remaining` answer that at a given instant.
	fn sticky(&self) -> Option<Sticky>;

	//#[deprecated]
	/// Returns the event's timeline type.
	///
	/// This compatibility accessor delegates directly to `kind`. New callers
	/// can use either name without changing the returned value.
	#[inline]
	fn event_type(&self) -> &TimelineEventType { self.kind() }
}
