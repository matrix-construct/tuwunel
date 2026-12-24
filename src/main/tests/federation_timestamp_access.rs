#![cfg(test)]

use serde_json::{Value, json};
use tuwunel_core::{
	Result,
	ruma::{
		MilliSecondsSinceUnixEpoch, OwnedRoomId, RoomId,
		api::{
			Direction, OutgoingRequest, OutgoingRequestExt,
			federation::{
				authentication::{ServerSignatures, XMatrixSigningInput},
				event::get_event_by_timestamp::v1::Request as TimestampRequest,
			},
			path_builder::SinglePath,
		},
	},
};
use tuwunel_service::Services;

use self::{
	client::{Client, register},
	fixture::boot,
};

mod client;
mod fixture;

#[test]
fn timestamp_route_requires_room_access() -> Result { boot("timestamp-access", [], exercise) }

async fn exercise(services: &Services, base: &str) -> Result {
	let token = "timestamp-access-regression-token";

	register(services, "timestamp", token).await?;

	let room_id = create_room(services, base, token).await?;
	let response = timestamp(services, base, &room_id).await?;

	assert_eq!(response.0, 200, "joined room: {}", response.1);

	// A knock is only a request to join, so a pending one must not keep the
	// room open to this server once none of its users is joined.
	let knocker_token = "timestamp-access-knocker-access-token";

	register(services, "knocker", knocker_token).await?;

	let knock_url = format!("{base}/_matrix/client/v3/knock/{room_id}");

	post(services, &knock_url, knocker_token).await?;
	let leave_url = format!("{base}/_matrix/client/v3/rooms/{room_id}/leave");

	post(services, &leave_url, token).await?;

	let response = timestamp(services, base, &room_id).await?;

	assert_eq!(response.0, 403, "left room with a pending knock: {}", response.1);

	let body: Value = serde_json::from_str(&response.1)?;

	assert_eq!(body["error"], "M_FORBIDDEN: Server is not in room.");

	Ok(())
}

async fn timestamp(services: &Services, base: &str, room_id: &RoomId) -> Result<(u16, String)> {
	let request = TimestampRequest::new(
		room_id.to_owned(),
		MilliSecondsSinceUnixEpoch::now(),
		Direction::Backward,
	);

	send(services, base, request).await
}

async fn send<T>(services: &Services, base: &str, request: T) -> Result<(u16, String)>
where
	T: OutgoingRequest<Authentication = ServerSignatures, PathBuilder = SinglePath>,
{
	let server_name = services.globals.server_name().to_owned();
	let auth = XMatrixSigningInput::new(
		server_name.clone(),
		server_name,
		services.server_keys.keypair(),
	);

	let request = request.try_into_http_request::<Vec<u8>>(base, auth, ())?;
	let response = services
		.client
		.clients
		.default
		.execute(request.try_into()?)
		.await?;

	let status = response.status().as_u16();
	let body = response.text().await?;

	Ok((status, body))
}

async fn create_room(services: &Services, base: &str, token: &str) -> Result<OwnedRoomId> {
	Client { services, base, token }
		.create_room(&json!({
			"initial_state": [{
				"type": "m.room.join_rules",
				"state_key": "",
				"content": { "join_rule": "knock" },
			}],
		}))
		.await
}

async fn post(services: &Services, url: &str, token: &str) -> Result {
	services
		.client
		.clients
		.default
		.post(url)
		.bearer_auth(token)
		.json(&json!({}))
		.send()
		.await?
		.error_for_status()?;

	Ok(())
}
