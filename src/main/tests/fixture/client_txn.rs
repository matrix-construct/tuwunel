//! Recorded client transactions for the tests that declare this module by path.
//!
//! It stands apart from the boot fixture, whose other users would carry it as
//! dead code.

use tuwunel_core::ruma::EventId;
use tuwunel_service::{Services, transaction_ids::ClientTxn};

/// Records an event as the answer to a client's transaction.
///
/// The record is written when this returns, so a retry finds it.
pub(crate) fn record_client_txn(
	services: &Services,
	client_txn: ClientTxn<'_>,
	event_id: &EventId,
) {
	let mut txn = services.db.txn();

	services
		.transaction_ids
		.add_client_txnid_batch(&mut txn, client_txn, event_id.as_bytes());

	txn.execute();
}
