use std::collections::BTreeMap;

use axum::extract::State;
use ruma::{
	DeviceId,
	api::{
		client::to_device::send_event_to_device,
		error::ErrorKind,
		federation::{self, transactions::edu::DirectDeviceContent},
	},
	events::AnyToDeviceEventContent,
	serde::Raw,
	to_device::DeviceIdOrAllDevices,
};
use tuwunel_core::{Err, Error, Result, utils::result::LogErr};
use tuwunel_service::{sending::EduBuf, users::device::MAX_DEVICE_ID_LENGTH};

use crate::RumaInline;

/// Largest serialized content of one to-device message.
///
/// Synapse refuses larger content with the same limit, measured the same way on
/// canonical JSON. Together with the cap on recipient device IDs it keeps the
/// EDU carrying a message for a remote device far inside a peer's request limit.
const MAX_CONTENT_BYTES: usize = 65_536;

/// # `PUT /_matrix/client/r0/sendToDevice/{eventType}/{txnId}`
///
/// Send a to-device event to a set of client devices.
///
/// The transaction ID stays locked from the lookup to the record, so a
/// simultaneous retry waits and is answered from the record. The ID is recorded
/// last, so an interruption can repeat messages but loses none.
pub(crate) async fn send_event_to_device_route(
	State(services): State<crate::State>,
	body: RumaInline<send_event_to_device::v3::Request>,
) -> Result<send_event_to_device::v3::Response> {
	let sender_user = body.sender_user();
	let sender_device = body.sender_device.as_deref();
	let event_type: &str = &body.event_type.to_cow_str();
	let _txn_lock = services.transaction_ids.lock(&body.txn_id).await;

	// Check if this is a new transaction id
	if services
		.transaction_ids
		.existing_to_device_txnid(sender_user, sender_device, &body.txn_id, event_type)
		.await
		.is_ok()
	{
		return Ok(send_event_to_device::v3::Response {});
	}

	// Checked before any delivery, so a refused request queues nothing.
	if body
		.messages
		.values()
		.flat_map(BTreeMap::iter)
		.any(too_large)
	{
		return Err!(Request(TooLarge("To-device message is too large.")));
	}

	for (target_user_id, map) in &body.messages {
		for (target_device_id_maybe, event) in map {
			if !services.globals.user_is_local(target_user_id) {
				let mut map = BTreeMap::new();
				map.insert(target_device_id_maybe.clone(), event.clone());
				let mut messages = BTreeMap::new();
				messages.insert(target_user_id.clone(), map);

				let mut buf = EduBuf::new();
				serde_json::to_writer(
					&mut buf,
					&federation::transactions::edu::Edu::DirectToDevice(DirectDeviceContent {
						sender: sender_user.to_owned(),
						ev_type: body.event_type.clone(),
						message_id: services.globals.next_count().to_string().into(),
						messages,
					}),
				)
				.expect("DirectToDevice EDU can be serialized");

				services
					.sending
					.send_edu_server(target_user_id.server_name(), buf)?;

				continue;
			}

			let event = event
				.deserialize_as()
				.map_err(|_| Error::BadRequest(ErrorKind::InvalidParam, "Event is invalid"))?;

			services
				.sending
				.send_to_device_local(
					sender_user,
					target_user_id,
					target_device_id_maybe,
					event_type,
					&event,
				)
				.await
				.log_err()
				.ok();
		}
	}

	// Save transaction id with empty data
	services.transaction_ids.add_to_device_txnid(
		sender_user,
		sender_device,
		&body.txn_id,
		event_type,
	);

	Ok(send_event_to_device::v3::Response {})
}

/// Whether one message is too large to queue.
///
/// Its content may not pass `MAX_CONTENT_BYTES`. No device can have an ID past
/// `MAX_DEVICE_ID_LENGTH`, so neither may its recipient.
fn too_large((target, event): (&DeviceIdOrAllDevices, &Raw<AnyToDeviceEventContent>)) -> bool {
	let long_id = |device_id: &DeviceId| device_id.as_str().len() > MAX_DEVICE_ID_LENGTH;

	event.json().get().len() > MAX_CONTENT_BYTES
		|| matches!(target, DeviceIdOrAllDevices::DeviceId(device_id) if long_id(device_id))
}
