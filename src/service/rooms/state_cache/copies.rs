//! Account data a join copies from its room's predecessor.
//!
//! A local user's first join, the first recorded for them in the room, copies
//! the predecessor's room tags and adds the room to each `m.direct` list naming
//! the predecessor; a local join with `copy_push_rule` set also copies the
//! user's push rule for the predecessor. The copies are read under the user's
//! account data lock and staged with the join's membership rows, keyed by its
//! count, so they commit together.

use std::borrow::Cow;

use futures::{StreamExt, future::join3};
use ruma::{
	OwnedEventId, OwnedRoomId, RoomId, UserId,
	events::{
		GlobalAccountDataEventType, RoomAccountDataEventType, StateEventType,
		direct::DirectEvent, room::create::PreviousRoom,
	},
};
use serde::Deserialize;
use serde_json::Value as JsonValue;
use tuwunel_core::{
	Result, implement, is_equal_to,
	utils::{BoolExt, IterStream, result::LogErr},
	warn,
};
use tuwunel_database::Txn;
use tuwunel_matrix::{
	Event, PduCount, StateKey,
	room::state::resolution::{FetchState, StateMap},
};

use super::update::{Joined, Rows};
use crate::{
	account_data::{MergedRevision, Revision, Updating},
	rooms::state::HeldState,
};

/// The account data revisions one join copies, one slot each.
///
/// The slots hold the tags, the `m.direct` listing and the push rule, in that
/// order; a copy not made leaves its slot empty.
type Revisions<'a> = [Option<Revision<'a>>; 3];

/// Account data a join copies from its room's predecessor.
///
/// A plan names what to copy; reading it takes the user's account data lock,
/// which the copies hold until their write commits.
pub(super) enum Copies<'a> {
	None,
	Planned(Plan),
	Read(Box<Copied<'a>>), // cold arm, outweighing the other variants
}

pub(super) struct Plan {
	predecessor: OwnedRoomId,
	first_join: bool,
	push_rule: bool,
}

pub(super) struct Copied<'a> {
	updating: Updating,
	revisions: Revisions<'a>,
}

/// What a join's copies are planned from.
///
/// `at` is the state whose create event gives the predecessor; `None` reads the
/// room's current state.
pub(super) struct Planning<'a> {
	pub(super) room_id: &'a RoomId,
	pub(super) user_id: &'a UserId,
	pub(super) rows: &'a Rows<'a>,
	pub(super) push_rule: bool,
	pub(super) at: Option<&'a StateMap<OwnedEventId>>,
}

#[derive(Deserialize)]
struct Predecessor {
	predecessor: Option<PreviousRoom>,
}

/// Plans the account data a local user's join copies from its room's
/// predecessor.
///
/// A first join copies the predecessor's tags and adds the room to each
/// `m.direct` list naming the predecessor. A join with `copy_push_rule` set
/// copies the user's push rule for the predecessor. The predecessor is read
/// from the create event in `at`, else in the room's current state. A room with
/// no readable predecessor copies nothing.
#[implement(super::Service)]
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		%room_id,
		%user_id,
		push_rule,
		at = at.is_some(),
	)
)]
pub(super) async fn plan_copies(
	&self,
	Planning { room_id, user_id, rows, push_rule, at }: Planning<'_>,
) -> Copies<'static> {
	let Rows::Joined(Joined { first: first_join, .. }) = *rows else {
		return Copies::None;
	};

	if !(first_join || push_rule) || !self.services.globals.user_is_local(user_id) {
		return Copies::None;
	}

	let accessor = &self.services.state_accessor;
	let create = match at {
		| None =>
			accessor
				.room_state_get_content(room_id, &StateEventType::RoomCreate, "")
				.await,
		| Some(state) => HeldState { services: &self.services, ids: state }
			.get(StateEventType::RoomCreate, StateKey::new())
			.await
			.and_then(|event| event.get_content()),
	};

	let Ok(Predecessor { predecessor: Some(predecessor) }) = create else {
		return Copies::None;
	};

	Copies::Planned(Plan {
		predecessor: predecessor.room_id,
		first_join,
		push_rule,
	})
}

/// Reads a join's copies under the user's account data lock.
///
/// A failed read omits only that copy. An `m.direct` merge error, which the
/// merge and the event it encodes rule out, is logged.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip(self))]
pub(super) async fn copies<'a>(
	&self,
	room_id: &'a RoomId,
	user_id: &'a UserId,
	Plan { predecessor, first_join, push_rule }: Plan,
) -> Copied<'a> {
	let account_data = &self.services.account_data;
	let updating = account_data.lock(user_id).await;

	let tags = first_join.then_async(|| self.copied_tags(room_id, user_id, &predecessor));

	let direct =
		first_join.then_async(|| self.copied_direct(&updating, room_id, user_id, &predecessor));

	let rule = push_rule.then_async(|| {
		account_data.copied_room_push_rule(&updating, user_id, &predecessor, room_id)
	});

	let (tags, direct, rule) = join3(tags, direct, rule).await;
	let direct = direct
		.transpose()
		.log_err()
		.ok()
		.flatten()
		.flatten();

	let rule = rule.transpose().ok().flatten().flatten();
	let revisions = [tags.flatten(), direct, rule];

	Copied { updating, revisions }
}

#[implement(super::Service)]
#[tracing::instrument(skip(self), level = "debug")]
async fn copied_tags<'a>(
	&self,
	room_id: &'a RoomId,
	user_id: &'a UserId,
	predecessor: &RoomId,
) -> Option<Revision<'a>> {
	let tags: JsonValue = self
		.services
		.account_data
		.get_room(predecessor, user_id, RoomAccountDataEventType::Tag)
		.await
		.ok()?;

	Revision::new(Some(room_id), user_id, RoomAccountDataEventType::Tag, Cow::Owned(tags)).ok()
}

#[implement(super::Service)]
#[tracing::instrument(skip(self, updating), level = "debug")]
async fn copied_direct<'a>(
	&self,
	updating: &Updating,
	room_id: &'a RoomId,
	user_id: &'a UserId,
	predecessor: &RoomId,
) -> MergedRevision<'a> {
	let event_type = GlobalAccountDataEventType::Direct
		.to_cow_str()
		.as_ref()
		.into();

	let merge = |event: Result<Option<DirectEvent>>| {
		let event = event
			.inspect_err(|error| warn!(%error, "Unreadable m.direct, new room not added"))
			.ok()
			.flatten()
			.and_then(|event| with_successor(event, predecessor, room_id));

		Ok(event)
	};

	self.services
		.account_data
		.merged(updating, None, user_id, event_type, merge)
		.await
}

/// Returns the mapping with the room beside its predecessor, when at least one
/// list names the predecessor.
///
/// Every counterparty list naming the predecessor gains the room and keeps the
/// predecessor, so either room still reads as direct.
fn with_successor(
	mut event: DirectEvent,
	predecessor: &RoomId,
	room_id: &RoomId,
) -> Option<DirectEvent> {
	let listed = event
		.content
		.values_mut()
		.filter(|room_ids| room_ids.iter().any(is_equal_to!(predecessor)))
		.fold(false, |_, room_ids| {
			room_ids.push(room_id.to_owned());
			true
		});

	listed.then_some(event)
}

/// Queues a join's copied account data, each revision keyed by the join's
/// count.
///
/// The lock the copies were read under is handed back to be held until the
/// write commits.
#[implement(super::Service)]
pub(super) async fn stage_copies(
	&self,
	txn: Txn,
	Copied { updating, revisions }: Copied<'_>,
	count: PduCount,
) -> (Txn, Option<Updating>) {
	let account_data = &self.services.account_data;
	let count = count.into_unsigned();
	let stage = |txn, revision| account_data.stage(txn, &updating, revision, count);
	let txn = revisions
		.into_iter()
		.flatten()
		.stream()
		.fold(txn, stage)
		.await;

	(txn, Some(updating))
}
