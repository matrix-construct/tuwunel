//! Durable transaction-response deduplication.
//!
//! Opaque response bytes are keyed by user, optional device, and transaction
//! identifier. Room operations add a domain tag, the room, and a scope (the
//! event type of a send, the target of a redaction) so independent scopes
//! cannot replay one another's responses. To-device sends add their own tag
//! and the event type. A remote server has one record of its own, holding the
//! message IDs of its latest to-device transaction.

use std::sync::Arc;

use ruma::{
	DeviceId, EventId, OwnedServerName, OwnedTransactionId, RoomId, ServerName, TransactionId,
	UserId,
};
use tuwunel_core::{
	Result, implement, is_equal_to,
	utils::{MutexMap, MutexMapGuard},
};
use tuwunel_database::{Handle, Map, SEP, Txn};

/// Persistent transaction-response lookup service.
///
/// Responses remain stored across process restarts and have no service-level
/// expiry. Adding a response for an existing key replaces the stored bytes.
/// Lookup and insertion are separate operations; a route whose lookup is not
/// already serialized by a room lock holds [`Service::lock`] from its lookup
/// through its response. A server's to-device record has a lock of its own,
/// [`Service::lock_to_device_record`].
pub struct Service {
	db: Data,

	/// Serializes requests under one transaction identifier; an entry lives
	/// only while held.
	locks: MutexMap<OwnedTransactionId, ()>,

	/// Serializes the to-device messages of one server; an entry lives only
	/// while held.
	record_locks: MutexMap<OwnedServerName, ()>,
}

/// A client transaction against one room.
///
/// Paired with a [`RoomScope`], it keys the response a retry replays.
#[derive(Clone, Copy)]
pub struct RoomTxn<'a> {
	/// The user who sent the transaction.
	pub user_id: &'a UserId,

	/// The sending device, absent for a device-less sender.
	pub device_id: Option<&'a DeviceId>,

	/// The client's transaction identifier.
	pub txn_id: &'a TransactionId,

	/// The room the transaction acts on.
	pub room_id: &'a RoomId,
}

/// What a room transaction acts on within its room.
///
/// Each variant has its own domain tag, so a send and a redaction never share
/// a key.
#[derive(Clone, Copy)]
pub enum RoomScope<'a> {
	/// A send, scoped by its event type.
	Send(&'a str),

	/// A redaction, scoped by its target event.
	Redact(&'a EventId),

	/// A delayed event's scheduling, scoped by its event type.
	Delayed(&'a str),
}

/// The key a client transaction's response is recorded under.
///
/// A local append records the ID of the event the transaction sends under
/// this key in the event's own write, so a retry finds the ID whenever that
/// event exists. When a relay placed the event first, the sender records the
/// response once it finds that copy.
#[derive(Clone, Copy)]
pub enum ClientTxn<'a> {
	/// A room operation, under its scoped key.
	Room(RoomTxn<'a>, RoomScope<'a>),

	/// A request under the unscoped key of user, device and transaction.
	Legacy {
		/// The user who sent the request.
		user_id: &'a UserId,

		/// The sending device, absent for a device-less sender.
		device_id: Option<&'a DeviceId>,

		/// The request's transaction identifier.
		txn_id: &'a TransactionId,
	},
}

/// The message IDs of a server's latest to-device transaction.
///
/// It is empty for a server without one.
pub struct ToDeviceRecord<'a>(Option<Handle<'a>>);

struct Data {
	userdevicetxnid_response: Arc<Map>,
}

type Key<'a> = (&'a UserId, Option<&'a DeviceId>, &'a TransactionId);
type RoomKey<'a> = (
	&'a UserId,
	Option<&'a DeviceId>,
	&'a TransactionId,
	&'static str,
	&'a RoomId,
	&'a str,
);

type ToDeviceKey<'a> =
	(&'a UserId, Option<&'a DeviceId>, &'a TransactionId, &'static str, &'a str);

type ToDeviceRecordKey<'a> = (&'a ServerName, &'static str);

const ROOM_SEND_TAG: &str = "room-send";
const ROOM_REDACT_TAG: &str = "room-redact";
const ROOM_DELAYED_TAG: &str = "room-delayed";
const TO_DEVICE_TAG: &str = "to-device";

/// The longest message ID a server's record keeps, in bytes.
///
/// The specification allows 32 codepoints. The record is read again on the
/// server's next to-device transaction, so its size must not be the server's to
/// choose.
const RECORDED_ID_MAX: usize = 255;

impl ToDeviceRecord<'_> {
	/// Reports whether the record holds a message ID.
	///
	/// Only a whole ID matches, and an empty record holds none.
	#[must_use]
	pub fn contains(&self, message_id: &TransactionId) -> bool {
		self.0
			.iter()
			.flat_map(|ids| ids.split(is_equal_to!(&SEP)))
			.any(is_equal_to!(message_id.as_bytes()))
	}
}

impl crate::Service for Service {
	fn build(args: &crate::Args<'_>) -> Result<Arc<Self>> {
		Ok(Arc::new(Self {
			db: Data {
				userdevicetxnid_response: args.db["userdevicetxnid_response"].clone(),
			},
			locks: MutexMap::new(),
			record_locks: MutexMap::new(),
		}))
	}

	fn name(&self) -> &str { crate::service::make_name(std::module_path!()) }
}

#[implement(Service)]
/// Locks one transaction identifier against a simultaneous request.
///
/// Held from a lookup through the response it records, so a retry arriving
/// meanwhile finds the first request's response.
pub async fn lock(&self, txn_id: &TransactionId) -> MutexMapGuard<OwnedTransactionId, ()> {
	self.locks.lock(txn_id).await
}

#[implement(Service)]
/// Queues a response under a client transaction's key into a batch.
///
/// The response commits with the caller's other writes, so a retry never
/// finds the operation without its response or the response without it.
pub fn add_client_txnid_batch(&self, batch: &mut Txn, client_txn: ClientTxn<'_>, data: &[u8]) {
	match client_txn {
		| ClientTxn::Room(txn, scope) => self.add_room_txnid_batch(batch, txn, scope, data),
		| ClientTxn::Legacy { user_id, device_id, txn_id } => {
			let key = txnid_key(user_id, device_id, txn_id);

			batch.put_raw(&self.db.userdevicetxnid_response, key, data);
		},
	}
}

#[implement(Service)]
/// Looks up a response under the legacy transaction scope.
///
/// The key contains the user, optional device, and transaction identifier.
/// A missing row remains a database not-found error, and a hit returns the
/// stored opaque bytes through a database handle.
pub async fn existing_txnid(
	&self,
	user_id: &UserId,
	device_id: Option<&DeviceId>,
	txn_id: &TransactionId,
) -> Result<Handle<'_>> {
	let key = txnid_key(user_id, device_id, txn_id);

	self.db.userdevicetxnid_response.qry(&key).await
}

#[implement(Service)]
/// Records a response under a scoped room transaction key.
///
/// A domain tag, the room, and the scope extend the legacy key so unrelated
/// room operations cannot alias. Writing the same complete key again replaces
/// its opaque response bytes.
pub fn add_room_txnid(&self, txn: RoomTxn<'_>, scope: RoomScope<'_>, data: &[u8]) {
	let key = room_txnid_key(txn, scope);

	self.db
		.userdevicetxnid_response
		.put_raw(key, data);
}

#[implement(Service)]
/// Queues a response under a scoped room transaction key into a batch.
///
/// The response commits with the caller's other writes, so a retry never
/// finds the operation without its response or the response without it.
pub fn add_room_txnid_batch(
	&self,
	batch: &mut Txn,
	txn: RoomTxn<'_>,
	scope: RoomScope<'_>,
	data: &[u8],
) {
	batch.put_raw(&self.db.userdevicetxnid_response, room_txnid_key(txn, scope), data);
}

#[implement(Service)]
/// Looks up a response under a scoped room transaction key.
///
/// A domain tag, the room, and the scope extend the legacy key so unrelated
/// room operations cannot alias. A missing row remains a database not-found
/// error, and a hit returns the stored opaque bytes through a database handle.
pub async fn existing_room_txnid(
	&self,
	txn: RoomTxn<'_>,
	scope: RoomScope<'_>,
) -> Result<Handle<'_>> {
	let key = room_txnid_key(txn, scope);

	self.db.userdevicetxnid_response.qry(&key).await
}

#[implement(Service)]
/// Records a to-device send under its scoped transaction key.
///
/// A domain tag and the event type extend the legacy key, so a transaction
/// identifier reused for another event type or another endpoint is a new
/// request. The response is always empty.
pub fn add_to_device_txnid(
	&self,
	user_id: &UserId,
	device_id: Option<&DeviceId>,
	txn_id: &TransactionId,
	event_type: &str,
) {
	let key = to_device_txnid_key(user_id, device_id, txn_id, event_type);

	self.db.userdevicetxnid_response.put_raw(key, b"");
}

#[implement(Service)]
/// Looks up a to-device send under its scoped transaction key.
///
/// A domain tag and the event type extend the legacy key, so only a retry of
/// the same event type through this endpoint matches. A missing row remains a
/// database not-found error.
#[tracing::instrument(level = "trace", skip_all)]
pub async fn existing_to_device_txnid(
	&self,
	user_id: &UserId,
	device_id: Option<&DeviceId>,
	txn_id: &TransactionId,
	event_type: &str,
) -> Result<Handle<'_>> {
	let key = to_device_txnid_key(user_id, device_id, txn_id, event_type);

	self.db.userdevicetxnid_response.qry(&key).await
}

/// Locks a server's record against its other transactions.
///
/// Held from the lookup of the record to its replacement, so a resend arriving
/// meanwhile finds what the first copy delivered.
#[implement(Service)]
pub async fn lock_to_device_record(
	&self,
	origin: &ServerName,
) -> MutexMapGuard<OwnedServerName, ()> {
	self.record_locks.lock(origin).await
}

/// Reads the message IDs of a server's latest to-device transaction.
///
/// The latest one is enough for a server that waits for its answer before it
/// sends another, as it must, and resends from the oldest unanswered message
/// until then, as servers are seen to do. One that does not, or whose first copy
/// was cut short or reaches its messages only after a later transaction, can have
/// a transaction's messages delivered again: at most its 100 EDUs each time, where
/// a row per message repeated one. Such a late copy also puts its older record
/// back, so the next resend can repeat too. A failed read counts as no record,
/// which repeats messages and never loses one.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
pub async fn to_device_record(&self, origin: &ServerName) -> ToDeviceRecord<'_> {
	let key = to_device_record_key(origin);

	let record = self
		.db
		.userdevicetxnid_response
		.qry(&key)
		.await
		.ok();

	ToDeviceRecord(record)
}

/// Replaces a server's record with the message IDs of one transaction.
///
/// The caller writes it after delivery, and only for a transaction that brought
/// something new: a shorter resend would otherwise drop IDs still to be resent.
/// An ID too long to keep is left out, and a transaction with no other leaves
/// the record as it was.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
pub fn set_to_device_record<'a, Ids>(&self, origin: &ServerName, message_ids: Ids)
where
	Ids: Iterator<Item = &'a TransactionId>,
{
	let message_ids: Vec<_> = message_ids
		.map(TransactionId::as_bytes)
		.filter(|id| id.len().le(&RECORDED_ID_MAX))
		.collect();

	if message_ids.is_empty() {
		return;
	}

	self.db
		.userdevicetxnid_response
		.put_raw(to_device_record_key(origin), message_ids.join(&SEP));
}

fn txnid_key<'a>(
	user_id: &'a UserId,
	device_id: Option<&'a DeviceId>,
	txn_id: &'a TransactionId,
) -> Key<'a> {
	(user_id, device_id, txn_id)
}

fn room_txnid_key<'a>(txn: RoomTxn<'a>, scope: RoomScope<'a>) -> RoomKey<'a> {
	let (tag, scope) = match scope {
		| RoomScope::Send(event_type) => (ROOM_SEND_TAG, event_type),
		| RoomScope::Redact(event_id) => (ROOM_REDACT_TAG, event_id.as_str()),
		| RoomScope::Delayed(event_type) => (ROOM_DELAYED_TAG, event_type),
	};

	(txn.user_id, txn.device_id, txn.txn_id, tag, txn.room_id, scope)
}

fn to_device_txnid_key<'a>(
	user_id: &'a UserId,
	device_id: Option<&'a DeviceId>,
	txn_id: &'a TransactionId,
	event_type: &'a str,
) -> ToDeviceKey<'a> {
	(user_id, device_id, txn_id, TO_DEVICE_TAG, event_type)
}

// A server name never starts with '@', so this meets no user's key.
fn to_device_record_key(origin: &ServerName) -> ToDeviceRecordKey<'_> { (origin, TO_DEVICE_TAG) }

#[cfg(test)]
mod tests;
