use ruma::{EventId, RoomId, RoomVersionId, ServerName};

/// One event's evaluation in the federation receive pipeline.
///
/// `event_id` names the event being evaluated. An evaluation the event leads to
/// copies the rest: a previous or missing event keeps the recursion level, and
/// an event fetched with its auth chain goes one level deeper with its auth
/// events known.
#[derive(Clone, Copy)]
pub(super) struct Eval<'a> {
	pub(super) origin: &'a ServerName,
	pub(super) room_id: &'a RoomId,
	pub(super) event_id: &'a EventId,
	pub(super) room_version: &'a RoomVersionId,
	pub(super) create_event_id: &'a EventId,
	pub(super) recursion_level: usize,

	/// Whether the event's auth events were handled before it, so its admission
	/// fetches none.
	pub(super) auth_events_known: bool,
}

/// How an event reached the receive pipeline.
///
/// It decides whether the event is appended, and whether the antispam join
/// veto asks about it and which refusal soft-fails it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Intake {
	/// Backfilled history, stored as an outlier and never appended here.
	Backfilled,

	/// Pushed by a peer; the veto soft-fails a join only on a deny.
	Pushed,

	/// A joining server's own join, sent to complete the join through this
	/// server; the veto soft-fails it on any refusal.
	Joining,

	/// Built by this server once a handshake completed it; never vetoed.
	Built,

	/// Fetched to fill a gap before another event; never vetoed.
	Filled,
}

impl Intake {
	/// The intake a soft-failed event is weighed again under.
	///
	/// It was offered once already, so a gap fill that brings it back is
	/// weighed as a pushed event: a join the veto refused is asked again
	/// rather than cleared unasked.
	pub(super) fn reweighed(self) -> Self {
		match self {
			| Self::Filled => Self::Pushed,
			| intake => intake,
		}
	}
}
