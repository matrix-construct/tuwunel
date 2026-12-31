use std::collections::HashMap;

use futures::{StreamExt, TryStreamExt};
use ruma::{
	CanonicalJsonObject, EventId, OwnedEventId, OwnedRoomId, OwnedServerName, RoomId,
	api::{error::ErrorKind, federation::event::get_room_state},
};
use tuwunel_core::{
	Err, Error, Result, err, info,
	utils::{
		IterStream,
		result::LogErr,
		stream::{WidebandExt, automatic_width},
	},
};
use tuwunel_matrix::{
	Event, RoomVersionRules,
	pdu::{PduEvent, check_references, from_incoming_federation},
	room_version::rules as room_version_rules,
};
use tuwunel_service::Services;

use crate::admin_command;

#[admin_command]
#[tracing::instrument(level = "debug", skip(self))]
pub(super) async fn force_set_room_state_from_server(
	&self,
	room_id: OwnedRoomId,
	server_name: OwnedServerName,
) -> Result {
	// TODO: diverged from join remote

	if !self.services.state_cache.resident(&room_id).await {
		return Err!("We are not participating in the room / we don't know about the room ID.");
	}

	let first_pdu = self
		.services
		.timeline
		.latest_pdu_in_room(&room_id)
		.await
		.map_err(|_| err!(Database("Failed to find the latest PDU in database")))?;

	let room_version = self
		.services
		.state
		.get_room_version(&room_id)
		.await?;

	let rules = room_version_rules(&room_version)?;

	let remote_state_response = self
		.services
		.federation
		.execute(&server_name, get_room_state::v1::Request {
			room_id: room_id.clone(),
			event_id: first_pdu.event_id().to_owned(),
		})
		.await?;

	info!("Acquiring server signing keys for response events");
	self.services
		.server_keys
		.acquire_events_pubkeys(
			remote_state_response
				.auth_chain
				.iter()
				.chain(remote_state_response.pdus.iter()),
		)
		.await;

	let validate = |pdu| {
		self.services
			.server_keys
			.validate_and_add_event_id_no_fetch(pdu, &room_version)
	};

	info!("Going through room_state response PDUs");
	let state: HashMap<u64, OwnedEventId> = remote_state_response
		.pdus
		.iter()
		.stream()
		.wide_filter_map(async |pdu| {
			let (event_id, value, _) = match validated(validate(pdu).await)? {
				| Ok(event) => event,
				| Err(error) => return Some(Err(error)),
			};

			ingest_state_pdu(self.services, &room_id, &event_id, value, &rules)
				.await
				.transpose()
		})
		.try_collect()
		.await?;

	info!("Going through auth_chain response");
	remote_state_response
		.auth_chain
		.iter()
		.stream()
		.for_each_concurrent(automatic_width(), async |pdu| {
			let Ok((event_id, value, _)) = validate(pdu).await else {
				return;
			};

			if check_references(&value, &rules.event_format).is_err() {
				return;
			}

			let value = from_incoming_federation(&room_id, &event_id, value, &rules);

			self.services
				.timeline
				.add_outlier_unless_accepted(&event_id, &value)
				.await
				.log_err()
				.ok();
		})
		.await;

	info!("Forcing new room state");
	self.services
		.event_handler
		.resolve_and_force_state(&room_id, &room_version, state)
		.await?;

	self.write_str("Successfully forced the room state from the requested remote server.")
		.await
}

fn validated<T>(result: Result<T>) -> Option<Result<T>> {
	match result {
		| Ok(event) => Some(Ok(event)),
		| Err(error) if error.kind() == ErrorKind::TooLarge =>
			Some(Err(invalid_pdu(None, &error))),
		| Err(_) => None,
	}
}

fn invalid_pdu(event_id: Option<&EventId>, error: &Error) -> Error {
	err!(BadServerResponse(debug_error!(
		?event_id,
		?error,
		"Invalid PDU in fetching remote room state PDUs response"
	)))
}

async fn ingest_state_pdu(
	services: &Services,
	room_id: &RoomId,
	event_id: &EventId,
	value: CanonicalJsonObject,
	rules: &RoomVersionRules,
) -> Result<Option<(u64, OwnedEventId)>> {
	let (pdu, value) = PduEvent::from_measured_federation(room_id, event_id, value, rules)
		.map_err(|error| invalid_pdu(Some(event_id), &error))?;

	services
		.timeline
		.add_outlier_unless_accepted(event_id, &value)
		.await?;

	let Some(state_key) = &pdu.state_key else {
		return Ok(None);
	};

	let shortstatekey = services
		.short
		.get_or_create_shortstatekey(&pdu.kind.to_string().into(), state_key)
		.await?;

	Ok(Some((shortstatekey, pdu.event_id)))
}

#[cfg(test)]
mod tests {
	use tuwunel_core::{Err, Error, Result};

	use super::validated;

	#[test]
	fn force_state_size_errors() {
		let large: Result = Err!(Request(TooLarge("oversized")));
		let invalid: Result = Err!(BadServerResponse("invalid signature"));

		assert!(matches!(validated(large), Some(Err(Error::BadServerResponse(_)))));
		assert!(validated(invalid).is_none());
	}
}
