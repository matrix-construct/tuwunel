use std::{collections::BTreeMap, mem::take};

use axum::extract::State;
use futures::{FutureExt, StreamExt, TryFutureExt, future::join3};
use ruma::{
	OwnedUserId, ServerName, UserId,
	api::{
		client::device::Device,
		federation::{
			device::get_devices::{
				self,
				v1::{Response as GetDevicesResponse, UserDevice},
			},
			keys::{claim_keys, get_keys},
		},
	},
	uint,
};
use tuwunel_api_client::{KeyQuery, claim_keys_helper, get_keys_helper};
use tuwunel_core::{
	Err, Result,
	utils::{future::TryExtExt, stream::IterStream},
};
use tuwunel_service::Services;

use crate::RumaInline;

/// # `GET /_matrix/federation/v1/user/devices/{userId}`
///
/// Gets information on all devices of the user.
pub(crate) async fn get_devices_route(
	State(services): State<crate::State>,
	body: RumaInline<get_devices::v1::Request>,
) -> Result<get_devices::v1::Response> {
	let user_id = &body.user_id;
	if !services.globals.user_is_local(user_id) {
		return Err!(Request(InvalidParam("Tried to access user from other server.")));
	}

	if !answers_for(&services, body.origin(), user_id).await {
		return Ok(GetDevicesResponse {
			user_id: body.body.user_id,
			stream_id: uint!(0),
			devices: Vec::new(),
			self_signing_key: None,
			master_key: None,
		});
	}

	let allowed_signatures = |u: &UserId| u.server_name() == body.origin();
	let stream_id = services
		.users
		.get_devicelist_version(user_id)
		.map_ok(TryInto::try_into)
		.map_ok(Result::ok)
		.ok()
		.await;

	let master_key = services
		.users
		.get_master_key(user_id, &allowed_signatures)
		.ok();

	let self_signing_key = services
		.users
		.get_self_signing_key(user_id, &allowed_signatures)
		.ok();

	let devices = services
		.users
		.all_devices_metadata(user_id)
		.filter_map(async |Device { device_id, display_name, .. }: Device| {
			let device_display_name = services
				.config
				.profile
				.allow_device_name_federation
				.then_some(display_name)
				.flatten();

			services
				.users
				.get_device_keys(user_id, &device_id)
				.map_ok(|keys| UserDevice {
					device_id: device_id.clone(),
					device_display_name,
					keys,
				})
				.map(Result::ok)
				.await
		})
		.collect::<Vec<_>>();

	// size firewall
	let (master_key, self_signing_key, devices) = join3(master_key, self_signing_key, devices)
		.boxed()
		.await;

	Ok(GetDevicesResponse {
		user_id: body.body.user_id,
		stream_id: stream_id.flatten().unwrap_or_else(|| uint!(0)),
		devices,
		self_signing_key,
		master_key,
	})
}

/// # `POST /_matrix/federation/v1/user/keys/query`
///
/// Gets devices and identity keys for the given users.
pub(crate) async fn get_keys_route(
	State(services): State<crate::State>,
	mut body: RumaInline<get_keys::v1::Request>, // origin borrowed while the map moves
) -> Result<get_keys::v1::Response> {
	if body
		.device_keys
		.iter()
		.any(|(u, _)| !services.globals.user_is_local(u))
	{
		return Err!(Request(InvalidParam("User does not belong to this server.")));
	}

	let allow_device_name = services
		.config
		.profile
		.allow_device_name_federation;

	let device_keys = take(&mut body.body.device_keys);
	let device_keys = shared_users(&services, body.origin(), device_keys).await;
	let query = KeyQuery {
		sender_user: None,
		device_keys: &device_keys,
		allowed_signatures: |u: &UserId| Some(u.server_name()) == body.origin.as_deref(),
		include_display_names: allow_device_name,
		timeout: None,
	};

	let result = get_keys_helper(&services, query).await?;

	Ok(get_keys::v1::Response {
		device_keys: result.device_keys,
		master_keys: result.master_keys,
		self_signing_keys: result.self_signing_keys,
	})
}

/// # `POST /_matrix/federation/v1/user/keys/claim`
///
/// Claims one-time keys.
pub(crate) async fn claim_keys_route(
	State(services): State<crate::State>,
	mut body: RumaInline<claim_keys::v1::Request>, // origin borrowed while the map moves
) -> Result<claim_keys::v1::Response> {
	if body
		.one_time_keys
		.iter()
		.any(|(u, _)| !services.globals.user_is_local(u))
	{
		return Err!(Request(InvalidParam("Tried to access user from other server.")));
	}

	let one_time_keys = take(&mut body.body.one_time_keys);
	let one_time_keys = shared_users(&services, body.origin(), one_time_keys).await;
	let result = claim_keys_helper(&services, &one_time_keys, None).await?;

	Ok(claim_keys::v1::Response { one_time_keys: result.one_time_keys })
}

/// The requested users the origin may learn keys for.
///
/// The request passes through as it is unless
/// `encryption.limit_inbound_federation_key_queries_to_shared_rooms` is on, so
/// a user it drops is answered the way a nonexistent one is.
async fn shared_users<T>(
	services: &Services,
	origin: &ServerName,
	requested: BTreeMap<OwnedUserId, T>,
) -> BTreeMap<OwnedUserId, T>
where
	T: Send,
{
	if !limited(services) {
		return requested;
	}

	// Serial: each user's test fans out over that user's rooms.
	requested
		.into_iter()
		.stream()
		.filter_map(async |(user_id, value)| {
			services
				.state_cache
				.server_shares_room_with(origin, &user_id)
				.await
				.then_some((user_id, value))
		})
		.collect()
		.await
}

async fn answers_for(services: &Services, origin: &ServerName, user_id: &UserId) -> bool {
	!limited(services)
		|| services
			.state_cache
			.server_shares_room_with(origin, user_id)
			.await
}

#[inline]
fn limited(services: &Services) -> bool {
	services
		.config
		.encryption
		.limit_inbound_federation_key_queries_to_shared_rooms
}
