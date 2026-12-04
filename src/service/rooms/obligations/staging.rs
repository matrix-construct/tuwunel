//! Staging records, and the hints that wake the runner once they commit.

use std::sync::atomic::Ordering;

use loole::TrySendError;
use tuwunel_core::{implement, smallvec::SmallVec};
use tuwunel_database::Txn;
use tuwunel_matrix::pdu::RawPduId;

use super::{
	Effect, Service,
	key::{Key, encode},
};
use crate::globals::Permit;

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

impl Staging<'_> {
	/// Stages a record asking for `effect` on the event at `pdu_id`.
	///
	/// The record joins the transaction that owns its prerequisite, normally
	/// the event's own. One already stored for the same event and effect is
	/// overwritten with `value`.
	pub fn stage(&mut self, txn: &mut Txn, pdu_id: &RawPduId, effect: Effect, value: &[u8]) {
		self.hints
			.push(self.service.insert(txn, pdu_id, effect, value));
	}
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
		self.service
			.hooks
			.hinting(&self.service.services.globals, &self.hints);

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
