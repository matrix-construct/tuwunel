use futures::{Stream, StreamExt, TryFutureExt};
use ruma::{
	EventId, OwnedEventId, RoomId, UserId, events::ignored_user_list::IgnoredUserListEventContent,
};
use tuwunel_core::{
	Err, Result, boxed, implement,
	smallvec::SmallVec,
	trace,
	utils::{
		result::NotFound,
		stream::{BroadbandExt, IterStream, ReadyExt, TryIgnore},
	},
};
use tuwunel_database::{Interfix, Txn};
use tuwunel_matrix::{Event, Pdu, PduId, Requester};

use super::{
	ExtractRoomId, Service,
	typed_relations::{Tag, key_child, prefix},
};

/// The positions one event's index rows name, `None` for an unreadable row.
type Children = SmallVec<[Option<PduId>; 1]>;

/// The event IDs of `parent`'s references, oldest first (MSC2675, MSC3267).
///
/// They are all the `m.reference` children the requester may be shown, and stay
/// on a redacted parent. A state event has none. An event with more index rows
/// than the search limit gets no list, since the format has no sign for one cut
/// short; the rows are counted before any child is loaded.
///
/// The children are read one after another because callers already serve events
/// concurrently.
#[implement(Service)]
// Unspanned: span frames on this path overflow the debug-build worker stack.
// size firewall
#[boxed(debug)]
pub(super) async fn references<'a>(
	&'a self,
	requester: Requester<'a>,
	parent: &'a Pdu,
) -> Vec<OwnedEventId> {
	if parent.state_key().is_some() {
		return Vec::new();
	}

	let Ok(parent_id) = self
		.services
		.timeline
		.get_pdu_id(parent.event_id())
		.map_ok(PduId::from)
		.await
	else {
		return Vec::new();
	};

	let limit = self
		.services
		.server
		.config
		.rooms
		.relations
		.reference_search_limit;

	let children: Children = self
		.referenced_children(parent_id)
		.take(limit.saturating_add(1))
		.collect()
		.await;

	if children.is_empty() || children.len() > limit {
		return Vec::new();
	}

	let ignored = self
		.services
		.users
		.ignored_users(requester.user_id)
		.await;

	children
		.into_iter()
		.flatten()
		.stream()
		.filter_map(|child_id| {
			self.shown_reference(requester.user_id, ignored.as_ref(), child_id)
		})
		.collect()
		.await
}

/// Streams the positions of an event's stored references, oldest first, from
/// the typed index.
///
/// Every row yields an item, so a caller's limit counts the unreadable ones too.
#[implement(Service)]
fn referenced_children(&self, parent_id: PduId) -> impl Stream<Item = Option<PduId>> + Send + '_ {
	let prefix = prefix(parent_id.shortroomid, parent_id.count, Tag::Reference);
	let seek = prefix.clone();

	self.db
		.relatesto_typed
		.raw_keys_from(seek.as_slice())
		.ignore_err()
		.ready_take_while(move |key| key.starts_with(&prefix))
		.map(key_child)
}

/// The event ID of one stored reference, `None` unless the user may be shown it.
///
/// One that fails to load is `None` too: a purge removes the event and leaves
/// its index row.
#[implement(Service)]
// Unspanned: span frames on this path overflow the debug-build worker stack.
async fn shown_reference(
	&self,
	user_id: &UserId,
	ignored: Option<&IgnoredUserListEventContent>,
	child_id: PduId,
) -> Option<OwnedEventId> {
	let child = self
		.services
		.timeline
		.get_pdu_from_id(&child_id.into())
		.await
		.ok()
		.filter(|child| !child.is_redacted())?;

	self.shown_to(user_id, ignored, &child)
		.await
		.then_some(child.event_id)
}

/// Stages a reference record for each of `event_ids` in `room_id` into `txn`.
///
/// An event stages its prev events into its own write, so the records commit
/// with its row, or with its soft-fail marker when it is soft-failed.
#[implement(Service)]
pub fn stage_referenced<'a, I>(&self, txn: Txn, room_id: &RoomId, event_ids: I) -> Txn
where
	I: Iterator<Item = &'a EventId>,
{
	let referenced = &self.db.referencedevents;

	event_ids.fold(txn, |mut txn, event_id| {
		txn.put_raw(referenced, (room_id, event_id), []);
		txn
	})
}

/// Reports whether a stored event of the room cites `event_id` among its previous events.
///
/// A missing index entry returns `false`.
///
/// # Errors
///
/// Propagates any other index read error, so an unreadable row never reads as an
/// unreferenced leaf.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug", ret)]
pub async fn is_event_referenced(&self, room_id: &RoomId, event_id: &EventId) -> Result<bool> {
	let key = (room_id, event_id);
	let row = self.db.referencedevents.qry(&key).await;

	#[cfg(test)]
	let row = self.reference_probe.read(row);

	row.present().map(|row| row.is_some())
}

/// Records `event_id`'s soft-fail marker.
///
/// The marker commits before it returns; an event whose row must commit with it
/// stages it through `stage_soft_failed` instead.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub fn mark_event_soft_failed(&self, event_id: &EventId) {
	self.stage_soft_failed(self.services.db.txn(), event_id)
		.execute();
}

/// Stages `event_id`'s soft-fail marker into `txn`.
///
/// The marker commits when the caller executes the returned `txn`, together
/// with any other rows staged in it.
#[implement(Service)]
pub(crate) fn stage_soft_failed(&self, mut txn: Txn, event_id: &EventId) -> Txn {
	txn.insert_raw(&self.db.softfailedeventids, event_id.as_bytes(), []);
	txn
}

/// Reports whether `event_id` carries the soft-fail marker.
///
/// A missing marker returns `false`.
///
/// # Errors
///
/// Propagates any other marker read error, so an unreadable marker never reads
/// as absent.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug", ret)]
pub async fn is_event_soft_failed(&self, event_id: &EventId) -> Result<bool> {
	self.db
		.softfailedeventids
		.get(event_id)
		.await
		.present()
		.map(|marker| marker.is_some())
}

/// Returns a soft-failed event of a room, which outlier storage alone holds.
///
/// The event must carry a soft-fail marker, have no accepted timeline row, be
/// stored as an outlier and belong to `room_id`. Any other event is not found,
/// so a marker stranded on an accepted event leaves that event to the timeline.
/// A storage or decoding failure on the way is an error, never not found.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "trace")]
pub async fn get_soft_failed_outlier(&self, room_id: &RoomId, event_id: &EventId) -> Result<Pdu> {
	let marked = self
		.db
		.softfailedeventids
		.get(event_id)
		.await
		.present()?
		.is_some();

	// Almost every event on the federation serving paths carries no marker.
	if !marked {
		return Err!(Request(NotFound("Event is not soft-failed.")));
	}

	let accepted = self
		.services
		.timeline
		.get_pdu_id(event_id)
		.await
		.present()?;

	if accepted.is_some() {
		return Err!(Request(NotFound("Soft-failed event has a timeline row.")));
	}

	let pdu = self
		.services
		.timeline
		.get_outlier_pdu(event_id)
		.await?;

	if pdu.room_id != room_id {
		return Err!(Request(NotFound("Soft-failed event belongs to another room.")));
	}

	Ok(pdu)
}

/// Clears the soft-fail markers belonging to a room.
///
/// Markers are keyed by event alone, so each is matched to the room named by
/// its stored event, accepted or outlier. Unreadable events keep their markers.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub async fn delete_all_soft_failed_for_room(&self, room_id: &RoomId) {
	self.soft_failed_event_ids()
		.broad_filter_map(async |event_id| {
			self.services
				.timeline
				.get(&event_id)
				.await
				.is_ok_and(|event: ExtractRoomId| event.room_id == room_id)
				.then_some(event_id)
		})
		.ready_for_each(|event_id| self.clear_event_soft_failed(&event_id))
		.await;
}

/// Streams owned event IDs with soft-fail markers.
///
/// Each ID is copied before the database cursor advances.
#[implement(Service)]
pub fn soft_failed_event_ids(&self) -> impl Stream<Item = OwnedEventId> + Send + '_ {
	self.db
		.softfailedeventids
		.keys()
		.ignore_err()
		.map(|event_id: &EventId| event_id.to_owned())
}

/// Clears one event's soft-fail marker.
///
/// A later processing attempt can evaluate the event again.
#[implement(Service)]
pub fn clear_event_soft_failed(&self, event_id: &EventId) {
	self.db.softfailedeventids.remove(event_id);
}

/// Stages the clearing of a promoted event's soft-fail marker in the event's
/// write, blind.
///
/// The marker then goes exactly when the event enters the timeline.
#[implement(Service)]
pub(crate) fn stage_soft_fail_cleared(&self, txn: &mut Txn, event_id: &EventId) {
	txn.del_raw(&self.db.softfailedeventids, event_id.as_bytes());
}

#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub async fn delete_all_referenced_for_room(&self, room_id: &RoomId) -> Result {
	let prefix = (room_id, Interfix);

	self.db
		.referencedevents
		.keys_prefix_raw(&prefix)
		.ignore_err()
		.ready_for_each(|key| {
			trace!(?key, "Removing key");
			self.db.referencedevents.remove(key);
		})
		.await;

	Ok(())
}
