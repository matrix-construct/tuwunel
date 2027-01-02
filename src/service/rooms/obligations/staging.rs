//! Staging records, and the hints that wake the runner once they commit.

use std::sync::atomic::Ordering;

use loole::TrySendError;
use ruma::{EventId, RoomId};
use tuwunel_core::{Err, Result, implement, smallvec::SmallVec};
use tuwunel_database::Txn;
use tuwunel_matrix::pdu::RawPduId;

use super::{
	Effect, Service,
	key::{Audience, Key, adoption, appservice, encode, federation},
};
use crate::{globals::Permit, rooms::short::ShortStateHash};

/// The hints one producer owes the runner, usually one.
type Hints = SmallVec<[Key; 1]>;

/// Records one producer staged, hinted to the runner when this drops, which
/// must follow the commit of the transaction they were staged in.
///
/// It may own the producer's count permit, which it drops first, so each hint
/// also follows the retirement of the count gating its record. A producer that
/// returns an error or is cancelled after its commit still sends them; a hint
/// sent before its record commits can find nothing, leaving the record to the
/// next start's scan.
#[must_use]
pub struct Staging<'a> {
	service: &'a Service,
	hints: Hints,
	permit: Option<Permit>,
}

/// Schedules an event this server holds to be sent to its room's servers.
///
/// It serves an event a peer handed in through a membership handshake, and a
/// countersigned invite, which no local build hands off. The record commits
/// alone, under the room's state lock every producer of a record holds and
/// the event's lock, which a run holds from its recheck through its commit. An
/// event scheduled again is sent again, already sent or not, as a peer's
/// retried handshake asks: one scheduled during a run waits for it, rather than
/// being deleted with the record that run read. The record names the room's
/// state as it is under the state lock, so an event scheduled again names the
/// room as it is then.
///
/// # Errors
///
/// An event of another room than `room_id`, whose state would name the servers of
/// the wrong room, or a failed read of the room's short ID or state. Nothing is
/// staged.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip(self, pdu_id))]
pub async fn schedule_federation(
	&self,
	room_id: &RoomId,
	event_id: &EventId,
	pdu_id: &RawPduId,
) -> Result {
	let state_lock = self.services.state.mutex.lock(room_id).await;
	let event_lock = self
		.services
		.timeline
		.mutex_event
		.lock(event_id)
		.await;

	let shortroomid = self
		.services
		.short
		.get_shortroomid(room_id)
		.await?;

	if pdu_id.shortroomid() != shortroomid.to_be_bytes() {
		return Err!(Request(InvalidParam("The event is not in this room.")));
	}

	let version = self.services.manifold.pointer(room_id).await?;
	let txn = self.services.db.txn();
	let (txn, staging) = self
		.staging(None)
		.federation_in(txn, pdu_id, Audience::Room, version);

	txn.execute();
	drop(staging);
	drop(event_lock);
	drop(state_lock);

	Ok(())
}

/// Starts staging records, owning `permit` when the producer has one.
///
/// The producer keeps the guard until its transaction has committed, so the
/// runner is told of each record only once the record can be read.
#[implement(Service)]
pub fn staging(&self, permit: Option<Permit>) -> Staging<'_> {
	Staging {
		service: self,
		hints: Hints::new(),
		permit,
	}
}

/// Stages a federation record in `txn` as [`Self::stage_federation`] does,
/// handing back the write and the guard.
///
/// The caller commits the write before it drops the guard, so the runner's
/// hint follows the record's commit.
#[implement(Staging, generics = "<'a>", params = "<'a>")]
#[must_use]
pub fn federation_in(
	mut self,
	mut txn: Txn,
	pdu_id: &RawPduId,
	audience: Audience,
	version: Option<ShortStateHash>,
) -> (Txn, Self) {
	self.stage_federation(&mut txn, pdu_id, audience, version);
	(txn, self)
}

/// Stages a federation record handing the event at `pdu_id` to the servers
/// `audience` names.
///
/// The record keeps the audience and the room's state its producer staged it
/// under, `version`, not the servers, which the runner reads when it runs the
/// record.
#[implement(Staging, generics = "<'a>", params = "<'a>")]
pub fn stage_federation(
	&mut self,
	txn: &mut Txn,
	pdu_id: &RawPduId,
	audience: Audience,
	version: Option<ShortStateHash>,
) {
	self.stage(txn, pdu_id, Effect::Federation, &federation(audience, version));
}

/// Stages an appservice record handing the event at `pdu_id` to the
/// appservices it concerns.
///
/// The record names the room's state the event leaves, `version`, not the
/// appservices, which the runner reads when it runs the record.
#[implement(Staging, generics = "<'a>", params = "<'a>")]
pub fn stage_appservice(
	&mut self,
	txn: &mut Txn,
	pdu_id: &RawPduId,
	version: Option<ShortStateHash>,
) {
	self.stage(txn, pdu_id, Effect::Appservice, &appservice(version));
}

/// Stages a record adopting the standing replies of the root at `pdu_id`,
/// gated on the count this guard owns, or on zero when it owns none.
///
/// A later seed for the root overwrites the gate, so the producer stages it
/// under the room's state lock and drops this guard, retiring the count, before
/// it releases that lock.
#[implement(Staging, generics = "<'a>", params = "<'a>")]
pub fn stage_adoption(&mut self, txn: &mut Txn, pdu_id: &RawPduId) {
	let gate = self
		.permit
		.as_deref()
		.copied()
		.unwrap_or_default();

	self.stage(txn, pdu_id, Effect::AdoptReplies, &adoption(gate));
}

/// Stages a record asking for `effect` on the event at `pdu_id`.
///
/// The record joins the transaction that owns its prerequisite, normally the
/// event's own. One already stored for the same event and effect is
/// overwritten with `value`.
#[implement(Staging, generics = "<'a>", params = "<'a>")]
pub fn stage(&mut self, txn: &mut Txn, pdu_id: &RawPduId, effect: Effect, value: &[u8]) {
	self.hints
		.push(self.service.insert(txn, pdu_id, effect, value));
}

#[implement(Service)]
fn insert(&self, txn: &mut Txn, pdu_id: &RawPduId, effect: Effect, value: &[u8]) -> Key {
	let key = encode(pdu_id, effect.into());

	txn.insert_raw(&self.db.roomeffectpdu_obligation, &key, value);
	key
}

impl Drop for Staging<'_> {
	fn drop(&mut self) {
		drop(self.permit.take());

		#[cfg(test)]
		self.service.hooks.hinting(
			&self.service.services.globals,
			&self.service.db.roomeffectpdu_obligation,
			&self.hints,
		);

		self.hints
			.drain(..)
			.for_each(|hint| self.service.hint(hint));
	}
}

/// Wakes the runner for a committed record, or asks it to rescan.
///
/// A full channel sets the rescan flag, and the hint is offered once more: a
/// runner that emptied the channel before the flag was set then receives it,
/// and one still behind it has hints left to receive, so either way it reads
/// the flag. A closed channel leaves the record to the next start's scan.
#[implement(Service)]
pub(super) fn hint(&self, key: Key) {
	let (sender, _) = &self.hints;
	let Err(TrySendError::Full(key)) = sender.try_send(key) else {
		return;
	};

	#[cfg(test)]
	self.hooks.overflowed(&self.hints.1);

	self.rescan.store(true, Ordering::Release);
	sender.try_send(key).ok();
}
