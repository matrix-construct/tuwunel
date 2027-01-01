//! Evaluates user visibility and event-authoring permissions.
//!
//! Historical visibility checks combine event-time state with retained
//! membership metadata. Invite and tombstone checks use the normal event-build
//! pipeline as non-persisting authorization probes.

use futures::{FutureExt, TryFutureExt, future::OptionFuture};
use ruma::{
	EventId, RoomId, UserId,
	events::{
		StateEventType, TimelineEventType,
		room::{
			history_visibility::{HistoryVisibility, RoomHistoryVisibilityEventContent},
			member::{MembershipState, RoomMemberEventContent},
			power_levels::RoomPowerLevels,
			tombstone::RoomTombstoneEventContent,
		},
	},
};
use tuwunel_core::{
	Err, Result, boxed, err, implement,
	utils::{BoolExt, FutureBoolExt, OptionExt, result::NotFound, time::now_millis},
};
use tuwunel_matrix::{Event, PduCount, PduEvent, StateKey, pdu::PduBuilder};

use super::{Resolved, StateView};
use crate::rooms::state::RoomMutexGuard;

/// The state an event's visibility is judged against.
///
/// Only the event's own recorded state lets a change of history visibility also
/// be judged under the value it sets.
struct Snapshot {
	base: Resolved,

	/// The event's own recorded state, not the room's current state standing in.
	recorded: bool,
}

/// A redaction to judge: who asks for which event's, in which room.
///
/// The target is `None` when this server does not hold it.
pub(crate) struct RedactionBy<'a> {
	pub(crate) target: Option<&'a PduEvent>,
	pub(crate) sender: &'a UserId,
	pub(crate) room_id: &'a RoomId,

	/// Judged by the federation rule, as a received redaction is.
	pub(crate) federation: bool,
}

/// Reports whether a user may redact an event in a room.
///
/// Cross-room targets are denied, and so is a create event, without which other
/// servers could not join the room through this one. A local request for a
/// create or server ACL event returns a forbidden error that says why; a
/// received redaction of a server ACL is judged like any other, as the servers
/// it also reached apply it. A sender below the
/// redact level may redact their own events. Over federation that covers any
/// event from their server. Here it covers any local user's event when the
/// sender is a server admin.
/// Power-level failures fall back to create-event ownership and exact sender
/// equality.
#[implement(super::Service)]
pub async fn user_can_redact(
	&self,
	redacts: &EventId,
	sender: &UserId,
	room_id: &RoomId,
	federation: bool,
) -> Result<bool> {
	let target = self
		.services
		.timeline
		.get_pdu(redacts)
		.map(Result::ok)
		.await;

	self.may_redact(target.as_ref(), sender, room_id, federation)
		.await
}

/// Reports whether a user may redact `target`, read by the caller.
///
/// The rules are those of `user_can_redact`. `None` stands for an event this
/// server does not hold. A sender at the redact level may redact it, as may the
/// room's creator where no power levels can be read. Nobody else may, since only
/// the event shows whose it is.
#[implement(super::Service)]
#[tracing::instrument(level = "trace", skip_all)]
pub(crate) async fn may_redact(
	&self,
	target: Option<&PduEvent>,
	sender: &UserId,
	room_id: &RoomId,
	federation: bool,
) -> Result<bool> {
	let asked = RedactionBy { target, sender, room_id, federation };

	self.may_redact_under(None, asked).await
}

/// Reports whether a user may redact `target`, judged by the caller's read of
/// the room's power levels when it passes one.
///
/// The rules are those of `may_redact`. Passing the read avoids a second one,
/// whose failure the caller could not check.
#[implement(super::Service)]
#[tracing::instrument(level = "trace", skip_all)]
pub(crate) async fn may_redact_under(
	&self,
	power_levels: Option<Result<RoomPowerLevels>>,
	RedactionBy { target, sender, room_id, federation }: RedactionBy<'_>,
) -> Result<bool> {
	if target.is_some_and(|target| target.room_id() != room_id) {
		return Ok(false);
	}

	match target.map(Event::kind) {
		| Some(TimelineEventType::RoomCreate) if federation => return Ok(false),
		| Some(TimelineEventType::RoomCreate) =>
			return Err!(Request(Forbidden("Redacting m.room.create is not safe, forbidding."))),
		| Some(TimelineEventType::RoomServerAcl) if !federation =>
			return Err!(Request(Forbidden(
				"Redacting m.room.server_acl will result in the room being inaccessible for \
				 everyone (empty allow key), forbidding."
			))),
		| _ => {},
	}

	let power_levels = match power_levels {
		| Some(power_levels) => power_levels,
		| None => self.get_power_levels(room_id).await,
	};

	match power_levels {
		| Ok(power_levels) if power_levels.user_can_redact_event_of_other(sender) => Ok(true),
		| Ok(power_levels) => {
			let allowed = power_levels.user_can_redact_own_event(sender)
				&& target
					.map_async(|target| self.redacts_as_own(sender, target, federation))
					.await
					.unwrap_or(false);

			Ok(allowed)
		},
		| _ => {
			// Falling back on m.room.create to judge power level
			let Ok(room_create) = self
				.room_state_get(room_id, &StateEventType::RoomCreate, "")
				.await
			else {
				return Err!(Database(
					"No m.room.power_levels or m.room.create events in database for room"
				));
			};

			let allowed = room_create.sender() == sender
				|| target.is_some_and(|target| target.sender() == sender);

			Ok(allowed)
		},
	}
}

/// Whether the own-event rule lets `sender` redact `target`.
///
/// Over federation it covers every event sent from the sender's server, whose
/// own policy let the redaction through. Here that policy covers the sender's
/// own events and, for a server admin, those of any user of this server.
#[implement(super::Service)]
async fn redacts_as_own(&self, sender: &UserId, target: &PduEvent, federation: bool) -> bool {
	let author = target.sender();
	let same_server = author.server_name() == sender.server_name();

	match federation {
		| true => same_server,
		| false =>
			author == sender || same_server && self.services.admin.user_is_admin(sender).await,
	}
}

/// Reports whether a user may see an event under its historical visibility.
///
/// An event without recorded state, such as a room's create event or a
/// backfilled event, or with one that has no version, is judged by the room's
/// current state instead. It is hidden when the room has none, as it is when
/// the event's state cannot be read. Missing or invalid history visibility
/// defaults to `shared`, whose decision also accounts for the user's membership
/// intervals around the event. Per the spec's before-or-after rule, the user's
/// own membership event is visible under `joined` and `invited` when the
/// membership it sets qualifies, and a change of history visibility is visible
/// when either the value before it or the value it sets allows the user.
///
/// An accepted, unexpired sticky event (MSC4354) is visible to a user joined to
/// the room whatever its history visibility, and even when the event's state
/// fails to read, though not when the room has no state at all.
#[implement(super::Service)]
#[tracing::instrument(skip_all, level = "trace")]
pub async fn user_can_see_event<Pdu>(&self, user_id: &UserId, pdu: &Pdu) -> bool
where
	Pdu: Event,
{
	let visible = match self.event_snapshot(pdu).await {
		| Ok(None) => return false,
		| Err(error) => Err(error),
		| Ok(Some(ref snapshot)) => {
			let base = &snapshot.base;
			let history_visibility = self.history_visibility(base).await;
			let before = self
				.visible_at(user_id, pdu, base, Ok(history_visibility))
				.await;

			let after = self
				.after_side(user_id, pdu, snapshot, &before)
				.await;

			either_side(before, after)
		},
	};

	self.or_sticky(user_id, pdu, visible)
		.unwrap_or_else(|_| false)
		.await
}

/// Decides whether a user may see an event, keeping a failed read apart from a
/// denial.
///
/// Grants and denials follow [`Self::user_can_see_event`]. A failed read of the
/// snapshot, its history-visibility event or a membership record is returned as
/// an error unless another check grants the event regardless, such as the
/// sticky grant. On a failed history-visibility read `user_can_see_event`
/// assumes `shared` instead, and on any other it denies the event unless such a
/// check grants it. Absent history visibility is still `shared`, an absent
/// member event still `leave`, and an event recorded without state in a room
/// without any is still denied.
#[implement(super::Service)]
#[tracing::instrument(skip_all, level = "trace")]
pub async fn try_user_can_see_event<Pdu>(&self, user_id: &UserId, pdu: &Pdu) -> Result<bool>
where
	Pdu: Event,
{
	let visible = match self.event_snapshot(pdu).await {
		| Ok(None) => return Ok(false),
		| Err(error) => Err(error),
		| Ok(Some(ref snapshot)) => {
			let base = &snapshot.base;
			let history_visibility = self.try_history_visibility(base).await;
			let before = self
				.visible_at(user_id, pdu, base, history_visibility)
				.await;

			let after = self
				.after_side(user_id, pdu, snapshot, &before)
				.await;

			either_side(before, after)
		},
	};

	self.or_sticky(user_id, pdu, visible).await
}

/// Selects the snapshot an event's visibility is judged against.
///
/// That is the event's own, or the room's current state for an event recorded
/// without one, and `None` when the room has no state either. A recorded state
/// without a version is a missing one too: the migration of an older database
/// leaves out what it cannot place in a room, such as the state before an old
/// knock. Only a missing snapshot falls back, so a failed read cannot widen
/// access.
#[implement(super::Service)]
async fn event_snapshot<Pdu>(&self, pdu: &Pdu) -> Result<Option<Snapshot>>
where
	Pdu: Event,
{
	let state = &self.services.state;
	let recorded = state
		.pdu_shortstatehash(pdu.event_id())
		.await
		.present()?
		.map_async(|shortstatehash| self.resolve_versioned(shortstatehash))
		.map(Option::flatten)
		.await;

	if let Some(base) = recorded {
		return Ok(Some(Snapshot { base, recorded: true }));
	}

	let current = state
		.get_room_shortstatehash(pdu.room_id())
		.await
		.present()?
		.map_async(|shortstatehash| self.resolve(shortstatehash))
		.await
		.map(|base| Snapshot { base, recorded: false });

	Ok(current)
}

/// Checks the value a change of history visibility sets, when the value before
/// it did not grant the user and the event's own recorded state judged it.
///
/// An event judged by the room's current state instead, being backfilled or
/// only an outlier, gets no grant from its own content. Returning the future
/// directly spares the entry points an async frame of their own, which the
/// debug-build worker stack cannot afford.
#[implement(super::Service)]
fn after_side<'a, Pdu>(
	&'a self,
	user_id: &'a UserId,
	pdu: &'a Pdu,
	Snapshot { base, recorded }: &'a Snapshot,
	before: &Result<bool>,
) -> OptionFuture<impl Future<Output = Result<bool>> + Send + use<'a, Pdu>>
where
	Pdu: Event + 'a,
{
	matches!(before, Ok(true))
		.is_false()
		.and_is(*recorded)
		.and_then(|| set_history_visibility(pdu))
		.map_async(|after| self.visible_after(user_id, pdu, base, after))
}

/// Judges a change of history visibility under the value it sets.
///
/// Membership is the same on both sides of such an event, which changes none.
/// Only an event the timeline accepted is judged so: a soft-failed one also has
/// its own recorded state, but clients are not shown it.
#[implement(super::Service)]
// cold arm, kept off the debug-build worker stack every visibility caller shares
#[boxed(debug)]
async fn visible_after<'a, Pdu>(
	&'a self,
	user_id: &'a UserId,
	pdu: &'a Pdu,
	base: &'a Resolved,
	after: HistoryVisibility,
) -> Result<bool>
where
	Pdu: Event + 'a,
{
	let event_id = pdu.event_id();
	let position = self
		.services
		.timeline
		.pdu_position(event_id)
		.await?;

	if position.pdu_id(event_id)?.is_none() {
		return Ok(false);
	}

	self.visible_at(user_id, pdu, base, Ok(after))
		.await
}

/// Judges an event under the history visibility of its snapshot.
///
/// Read errors are returned to the caller, which can still grant a sticky
/// event.
#[implement(super::Service)]
async fn visible_at<Pdu>(
	&self,
	user_id: &UserId,
	pdu: &Pdu,
	base: &Resolved,
	history_visibility: Result<HistoryVisibility>,
) -> Result<bool>
where
	Pdu: Event,
{
	let membership = || self.try_user_membership(base, user_id);
	let own = || pdu.membership_for(user_id);

	match history_visibility {
		| Err(error) => Err(error),
		| Ok(HistoryVisibility::WorldReadable) => Ok(true),

		// Allow the user's own invite or join, or a user at least invited at the event
		| Ok(HistoryVisibility::Invited)
			if matches!(own(), Some(MembershipState::Join | MembershipState::Invite)) =>
			Ok(true),

		| Ok(HistoryVisibility::Invited) =>
			membership()
				.map_ok(|membership| {
					matches!(membership, MembershipState::Join | MembershipState::Invite)
				})
				.await,

		// Allow the user's own join, or a user joined at the event
		| Ok(HistoryVisibility::Joined) if matches!(own(), Some(MembershipState::Join)) =>
			Ok(true),

		| Ok(HistoryVisibility::Joined) =>
			membership()
				.map_ok(|membership| matches!(membership, MembershipState::Join))
				.await,

		// An unrecognized value is treated as shared.
		| Ok(HistoryVisibility::Shared | _) => self.user_shared_history(base, pdu, user_id).await,
	}
}

/// Grants a joined user's sticky event (MSC4354) whatever its history
/// visibility.
///
/// A failed read on either side is the error only when neither grants the
/// event.
#[implement(super::Service)]
async fn or_sticky<Pdu>(&self, user_id: &UserId, pdu: &Pdu, visible: Result<bool>) -> Result<bool>
where
	Pdu: Event,
{
	if matches!(visible, Ok(true)) {
		return Ok(true);
	}

	let sticky = self.user_sees_sticky(user_id, pdu).await;

	if matches!(sticky, Ok(true)) {
		return Ok(true);
	}

	visible.and(sticky)
}

/// Whether a user currently joined to the room may see a sticky event its
/// history visibility hides (MSC4354).
///
/// The event must be unexpired by its own sticky object, which a redaction
/// removes, and by its index row, which only an accepted event has. A failed
/// read is the error only when the other read does not deny the event.
#[implement(super::Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn user_sees_sticky<Pdu>(&self, user_id: &UserId, pdu: &Pdu) -> Result<bool>
where
	Pdu: Event,
{
	let now = now_millis();

	if pdu.sticky_until(now).is_none() {
		return Ok(false);
	}

	let indexed = self
		.services
		.sticky
		.try_indexed_unexpired(pdu.event_id(), now)
		.await;

	if matches!(indexed, Ok(false)) {
		return Ok(false);
	}

	let joined = self
		.services
		.state_cache
		.try_is_joined(user_id, pdu.room_id())
		.await;

	if matches!(joined, Ok(false)) {
		return Ok(false);
	}

	indexed.and(joined)
}

/// Whether a user may see an event under `shared` history visibility.
///
/// A current member sees the whole room, which the first check answers without
/// touching room state; a user joined at the event sees it too, and a former
/// member keeps events through the end of their last join. A failed read is the
/// error only when no check grants the event.
#[implement(super::Service)]
async fn user_shared_history<Pdu>(
	&self,
	base: &Resolved,
	pdu: &Pdu,
	user_id: &UserId,
) -> Result<bool>
where
	Pdu: Event,
{
	let joined = self
		.services
		.state_cache
		.try_is_joined(user_id, pdu.room_id())
		.await;

	if matches!(joined, Ok(true)) {
		return Ok(true);
	}

	let joined_at_event = self
		.try_user_membership(base, user_id)
		.map_ok(|membership| matches!(membership, MembershipState::Join))
		.await;

	if matches!(joined_at_event, Ok(true)) {
		return Ok(true);
	}

	let departed_after = self.departed_after(pdu, user_id).await;

	if matches!(departed_after, Ok(true)) {
		return Ok(true);
	}

	joined.and(joined_at_event).and(departed_after)
}

/// Whether a former member's last join ended no earlier than the event.
///
/// A user who never joined, who forgot the room, or whose departure or the
/// event's position is missing, is denied; a failed read or a position that
/// does not decode is an error. A later ban, invite or knock changes nothing.
#[implement(super::Service)]
async fn departed_after<Pdu>(&self, pdu: &Pdu, user_id: &UserId) -> Result<bool>
where
	Pdu: Event,
{
	let state_cache = &self.services.state_cache;
	let room_id = pdu.room_id();
	let event_id = pdu.event_id();

	let Some(ended) = state_cache
		.last_join_end(room_id, user_id)
		.await?
	else {
		return Ok(false);
	};

	let pdu_id = self
		.services
		.timeline
		.pdu_position(event_id)
		.await?
		.pdu_id(event_id)?;

	let visible =
		pdu_id.is_some_and(|pdu_id| pdu_id.pdu_count() <= PduCount::from_unsigned(ended));

	Ok(visible)
}

/// Reports whether a user may read the room's state events.
///
/// Whoever may read the current state (see `user_can_see_current_state`) is
/// admitted, as is a departed member, who reads the state after their departure.
/// `user_visible_state` makes the same decision when selecting the state.
#[implement(super::Service)]
#[tracing::instrument(skip_all, level = "trace")]
pub async fn user_can_see_state_events(&self, user_id: &UserId, room_id: &RoomId) -> bool {
	self.user_can_see_current_state(user_id, room_id)
		.await
		|| self.is_departed_member(user_id, room_id).await
}

/// Reports whether a user may read the room's current state.
///
/// A joined user may read it, as may anyone under world-readable history and a
/// pending invitee under invited history. Under `joined`, `shared` and any
/// value not understood (treated as `shared` by the spec), nobody else may.
#[implement(super::Service)]
async fn user_can_see_current_state(&self, user_id: &UserId, room_id: &RoomId) -> bool {
	if self
		.services
		.state_cache
		.is_joined(user_id, room_id)
		.await
	{
		return true;
	}

	match self.get_history_visibility(room_id).await {
		| HistoryVisibility::WorldReadable => true,
		| HistoryVisibility::Invited =>
			self.services
				.state_cache
				.is_invited(user_id, room_id)
				.await,
		| _ => false,
	}
}

/// Reports whether the end of a user's last join of a room is known.
///
/// This is the count `departure_count` selects the snapshot by. A leave or ban
/// that ended only an invite or a knock, or banned a user who never joined,
/// marks no departed member, and forgetting the room drops the count. A former
/// member who is invited again or knocks remains one.
#[implement(super::Service)]
async fn is_departed_member(&self, user_id: &UserId, room_id: &RoomId) -> bool {
	self.services
		.state_cache
		.last_join_end(room_id, user_id)
		.map_ok(|ended| ended.is_some())
		.map(Result::unwrap_or_default)
		.await
}

/// Selects the state a user may read.
///
/// A departed member reads the state after their departure, or after an earlier
/// `at`; a user allowed the current state reads it, or the state after `at`.
/// Anyone else, including a member whose departure was forgotten, reads none.
/// Callers check access first; selection rechecks it so lapsed admission cannot widen reads.
#[implement(super::Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub async fn user_visible_state(
	&self,
	user_id: &UserId,
	room_id: &RoomId,
	at: Option<PduCount>,
) -> Result<Option<StateView>> {
	let departure = self.departure_count(user_id, room_id).await?;

	match (departure, at) {
		| (Some(departure), _) if at.is_none_or(|at| departure <= at) =>
			self.departure_state(room_id, departure)
				.map_ok(Some)
				.await,

		| (None, _)
			if !self
				.user_can_see_current_state(user_id, room_id)
				.await =>
			Ok(None),

		| (_, Some(at)) =>
			self.services
				.timeline
				.shortstatehash_after(room_id, at)
				.map_ok(StateView::from)
				.map_ok(Some)
				.await,

		| (_, None) =>
			self.services
				.state
				.get_room_shortstatehash(room_id)
				.map_ok(StateView::from)
				.map_ok(Some)
				.map_err(|e| err!(Database("Missing state for {room_id:?}: {e:?}")))
				.await,
	}
}

/// Returns the timeline count at which a departed member's last join ended.
///
/// The count is bounded by the leave or ban in current state, so one recorded
/// after its event never reaches past the real departure. A joined user, one
/// who never joined, and one who forgot the room have none. Neither does a
/// former member who is invited again or knocks while the room's visibility
/// admits them to its current state.
#[implement(super::Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub async fn departure_count(
	&self,
	user_id: &UserId,
	room_id: &RoomId,
) -> Result<Option<PduCount>> {
	let state_cache = &self.services.state_cache;

	if state_cache.is_joined(user_id, room_id).await {
		return Ok(None);
	}

	let Some(ended) = state_cache
		.last_join_end(room_id, user_id)
		.await?
	else {
		return Ok(None);
	};

	if !state_cache.is_left(user_id, room_id).await
		&& self
			.user_can_see_current_state(user_id, room_id)
			.await
	{
		return Ok(None);
	}

	self.bounded_departure(user_id, room_id, ended)
		.await
}

/// Returns the timeline count of a once-joined user's latest departure.
///
/// Where `departure_count` keeps to the end of the last join, this follows a
/// later ban, declined invite or withdrawn knock, which a sync still has to
/// announce. A joined user, one who never joined, and one without a retained
/// departure have none.
#[implement(super::Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub async fn latest_departure_count(
	&self,
	user_id: &UserId,
	room_id: &RoomId,
) -> Result<Option<PduCount>> {
	let state_cache = &self.services.state_cache;

	if state_cache.is_joined(user_id, room_id).await
		|| !state_cache.once_joined(user_id, room_id).await
	{
		return Ok(None);
	}

	// Sequenced, so a user whose left count is gone skips the member event read.
	let Some(left_count) = state_cache
		.get_left_count(room_id, user_id)
		.await
		.optional()?
	else {
		return Ok(None);
	};

	self.bounded_departure(user_id, room_id, left_count)
		.await
}

#[implement(super::Service)]
async fn bounded_departure(
	&self,
	user_id: &UserId,
	room_id: &RoomId,
	count: u64,
) -> Result<Option<PduCount>> {
	let count = PduCount::from_unsigned(count);

	self.departure_event_count(user_id, room_id)
		.map_ok(|event_count| event_count.into_iter().chain([count]).min())
		.await
}

/// Returns the timeline count of the user's leave or ban in current state.
///
/// There is none when the member event is absent or sets any other
/// membership, or when the event has no timeline count.
#[implement(super::Service)]
#[tracing::instrument(skip(self), level = "debug")]
async fn departure_event_count(
	&self,
	user_id: &UserId,
	room_id: &RoomId,
) -> Result<Option<PduCount>> {
	let Some(member) = self
		.room_state_get(room_id, &StateEventType::RoomMember, user_id.as_str())
		.await
		.optional()?
	else {
		return Ok(None);
	};

	let content: RoomMemberEventContent = member.get_content()?;

	if !matches!(content.membership, MembershipState::Leave | MembershipState::Ban) {
		return Ok(None);
	}

	self.services
		.timeline
		.get_pdu_count(member.event_id())
		.await
		.optional()
}

/// Returns the state after a departed member's departure.
///
/// The departure is the member event at the count, and the state after it is
/// the event's own snapshot with the event applied, rather than the next
/// timeline event's snapshot: a remote event's snapshot follows its position
/// in the event graph, not in this timeline, so it can miss the departure or
/// include later state. Nothing is stored, so a read-only database answers the
/// same. A count holding no event, such as a departure recorded by a state
/// reset, or an event without a snapshot, falls back to the snapshot preceding
/// the next timeline event. Only the event's own view is checked against the
/// room, and any other failed read is an error.
#[implement(super::Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub async fn departure_state(&self, room_id: &RoomId, departure: PduCount) -> Result<StateView> {
	let view = self
		.departure_event_view(room_id, departure)
		.await?;

	if let Some(view) = view {
		self.check_view_room(&view, room_id)
			.map_err(|e| err!(Database("Departure {departure:?} from {room_id}: {e}")))
			.await?;

		return Ok(view);
	}

	self.services
		.timeline
		.shortstatehash_after(room_id, departure)
		.map_ok(StateView::from)
		.await
}

/// Returns the view of the departure event at the count, if it has a snapshot.
///
/// A count holding no event, or an event without a snapshot, has none. An
/// event of another room is an error.
#[implement(super::Service)]
async fn departure_event_view(
	&self,
	room_id: &RoomId,
	departure: PduCount,
) -> Result<Option<StateView>> {
	let pdu = self
		.services
		.timeline
		.get_pdu_at(room_id, departure)
		.await
		.present()?;

	let Some(pdu) = pdu else {
		return Ok(None);
	};

	if pdu.room_id() != room_id {
		return Err!(Database("Departure {departure:?} is not an event of {room_id}"));
	}

	self.state_after_event(&pdu).await.present()
}

/// Reports whether a user may discover or inspect a room.
///
/// Current join, invite, retained left membership, or world-readable history
/// grants access, as does a past join of a user who now knocks. Forgetting a
/// room clears the retained membership and can therefore remove this
/// visibility.
#[implement(super::Service)]
pub async fn user_can_see_room(&self, user_id: &UserId, room_id: &RoomId) -> bool {
	let state_cache = &self.services.state_cache;
	let joined = state_cache.is_joined(user_id, room_id);
	let invited = state_cache.is_invited(user_id, room_id);
	let left = state_cache.is_left(user_id, room_id);
	let world_readable = self.is_world_readable(room_id);

	joined.or3(invited, left, world_readable).await
		|| self.is_departed_member(user_id, room_id).await
}

/// Reports whether a user may peek into a room, as a room preview does.
///
/// A member always may, and anyone else only while the room's history is
/// world-readable. Unlike `user_can_see_room`, a pending invite or a retained
/// left membership grants nothing here.
#[implement(super::Service)]
#[tracing::instrument(skip_all, level = "trace")]
pub async fn user_can_peek(&self, user_id: &UserId, room_id: &RoomId) -> bool {
	// Sequenced rather than raced, so a member's point get skips the state read.
	self.services
		.state_cache
		.is_joined(user_id, room_id)
		.await
		|| self.is_world_readable(room_id).await
}

/// Reports whether the room's history was world-readable at an event.
///
/// A peek may show only such events, so an event without recorded state, or
/// with missing or invalid history visibility, does not qualify. The event that
/// makes the room world-readable counts as well, as the spec requires.
#[implement(super::Service)]
#[tracing::instrument(skip_all, level = "trace")]
pub async fn is_world_readable_at<Pdu>(&self, pdu: &Pdu) -> bool
where
	Pdu: Event,
{
	let opens_history = pdu.is_type_and_state_key(&TimelineEventType::RoomHistoryVisibility, "")
		&& pdu
			.get_content()
			.is_ok_and(|c: RoomHistoryVisibilityEventContent| {
				c.history_visibility == HistoryVisibility::WorldReadable
			});

	opens_history
		|| self.history_visibility_at(pdu.event_id()).await
			== Some(HistoryVisibility::WorldReadable)
}

/// Returns the history visibility in the state an event was sent in.
///
/// Missing or invalid history visibility reads as `shared`, and `None` means
/// the event's state is unrecorded or unreadable.
#[implement(super::Service)]
#[tracing::instrument(skip_all, level = "trace")]
async fn history_visibility_at(&self, event_id: &EventId) -> Option<HistoryVisibility> {
	self.services
		.state
		.pdu_shortstatehash(event_id)
		.await
		.ok()
		.map_async(|shortstatehash| self.history_visibility(shortstatehash))
		.await
}

/// Probes whether a sender may invite a target user.
///
/// The normal event-build, authorization, and signing path runs under the
/// caller's room-state lock, but the synthetic membership event is not stored.
/// Any build error denies the invite, while build-time ID allocations may remain.
#[implement(super::Service)]
pub async fn user_can_invite(
	&self,
	room_id: &RoomId,
	sender: &UserId,
	target_user: &UserId,
	state_lock: &RoomMutexGuard,
) -> bool {
	self.services
		.timeline
		.create_hash_and_sign_event(
			PduBuilder::state(
				target_user.as_str(),
				&RoomMemberEventContent::new(MembershipState::Invite),
			),
			sender,
			room_id,
			state_lock,
		)
		.await
		.is_ok()
}

/// Probes whether a user may send a room tombstone.
///
/// The user must currently be joined. The normal event-build, authorization,
/// and signing path evaluates a synthetic tombstone without storing it; any
/// build error denies permission, while build-time ID allocations may remain.
#[implement(super::Service)]
pub async fn user_can_tombstone(
	&self,
	room_id: &RoomId,
	user_id: &UserId,
	state_lock: &RoomMutexGuard,
) -> bool {
	if !self
		.services
		.state_cache
		.is_joined(user_id, room_id)
		.await
	{
		return false;
	}

	self.services
		.timeline
		.create_hash_and_sign_event(
			PduBuilder::state(StateKey::new(), &RoomTombstoneEventContent {
				replacement_room: room_id.into(), // placeholder,
				body: "Not a valid m.room.tombstone.".into(),
			}),
			user_id,
			room_id,
			state_lock,
		)
		.await
		.is_ok()
}

/// The value a change of history visibility sets.
///
/// Content that does not parse sets `shared`, as the snapshot readers read it.
fn set_history_visibility<Pdu>(pdu: &Pdu) -> Option<HistoryVisibility>
where
	Pdu: Event,
{
	pdu.is_type_and_state_key(&TimelineEventType::RoomHistoryVisibility, "")
		.then(|| {
			pdu.get_content().map_or(
				HistoryVisibility::Shared,
				|content: RoomHistoryVisibilityEventContent| content.history_visibility,
			)
		})
}

/// Combines the judgments before and after a change of history visibility.
///
/// A grant on either side outweighs a failed read on the other.
fn either_side(before: Result<bool>, after: Option<Result<bool>>) -> Result<bool> {
	match after {
		| None | Some(Ok(false)) => before,
		| Some(Ok(true)) => Ok(true),
		| Some(Err(error)) => before.and(Err(error)),
	}
}

#[cfg(test)]
mod tests;
