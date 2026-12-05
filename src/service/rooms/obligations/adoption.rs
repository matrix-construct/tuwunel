//! An adoption rebuilds a redacted root's thread summary from its standing
//! replies.
//!
//! A run holds the room's state lock, which every writer of a thread's summary
//! holds, before its root's, so no reply is recorded between its walk and its
//! commit. Its gate, the seeding redaction's count, is read from the record's
//! value and tested under those locks.

use std::iter::empty;

use tuwunel_core::{Result, implement, utils::result::NotFound};
use tuwunel_database::Txn;
use tuwunel_matrix::pdu::PduEvent;

use super::{
	Effect, Service,
	key::adoption_gate,
	runner::{Held, Record, own_value},
};
use crate::rooms::threads::{Recording, may_root_thread};

/// Prepares an adoption's transition, or `None` while its gate has not
/// retired.
///
/// Every read comes before staging, so a failed one stages nothing.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn adopt(
	&self,
	pdu: &PduEvent,
	record: Record<'_>,
	value: &[u8],
) -> Result<Option<Txn>> {
	let Some(has_sibling) = self.adoptable(record, value).await? else {
		return Ok(None);
	};

	let json = self
		.services
		.timeline
		.get_pdu_json_from_id(record.pdu_id)
		.await?;

	let recording = self
		.services
		.threads
		.adoption(*record.pdu_id, json, may_root_thread(pdu))
		.await?;

	Ok(Some(self.adoption_txn(pdu, recording, record, has_sibling)))
}

/// Tests an adoption's gates under its locks, returning whether the root also
/// has a row in the other map, or `None` while a gate has not retired.
///
/// The value is read under the run's locks, so a seed coalesced into it since
/// the lane was read is tested here. When both maps hold a row for the root,
/// each row's gate must have retired, as a count retires on its own and not
/// with those before it. Rebuilding from the standing replies then satisfies
/// both seeds, so the run deletes both rows.
#[implement(Service)]
async fn adoptable(&self, record: Record<'_>, value: &[u8]) -> Result<Option<bool>> {
	let retired = |gate| self.services.globals.count_retired(gate);

	if !retired(adoption_gate(value)) {
		return Ok(None);
	}

	let other = record.held.other();
	let sibling = self
		.records(other)
		.get(record.key)
		.await
		.present()?
		.map(|row| adoption_gate(own_value(other, &row)));

	if sibling.is_some_and(|gate| !retired(gate)) {
		return Ok(None);
	}

	Ok(Some(sibling.is_some()))
}

/// Builds an adoption's one write: the root's recorded summary, the delete of
/// the root's record and, when `has_sibling`, of its row in the other map.
///
/// They commit together, so a crash leaves either the record, to run again,
/// or the summary with no record left.
#[implement(Service)]
fn adoption_txn(
	&self,
	pdu: &PduEvent,
	recording: Recording<'_>,
	record: Record<'_>,
	has_sibling: bool,
) -> Txn {
	let (mut txn, _) = self.transition(Effect::AdoptReplies, pdu, empty(), record);

	if has_sibling {
		txn.del_raw(self.records(record.held.other()), record.key);
	}

	self.services
		.threads
		.stage_recording(&mut txn, recording);

	txn
}

#[implement(Held)]
#[inline]
fn other(self) -> Self {
	match self {
		| Self::Outstanding => Self::Parked,
		| Self::Parked => Self::Outstanding,
	}
}
