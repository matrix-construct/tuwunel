use std::{
	collections::{BTreeMap, HashMap},
	pin::pin,
	time::Duration,
};

use axum::extract::State;
use futures::{
	FutureExt, StreamExt,
	future::{join, join4},
};
use ruma::{
	CanonicalJsonObject, CanonicalJsonValue, DeviceId, OwnedDeviceId, OwnedUserId, ServerName,
	UserId,
	api::{
		client::{device::Device, keys::get_keys},
		federation::keys::get_keys::v1::{
			Request as FederationRequest, Response as FederationResponse,
		},
	},
	encryption::{CrossSigningKey, DeviceKeys},
	serde::Raw,
};
use serde_json::value::to_raw_value;
use tuwunel_core::{
	Result, debug_warn, implement,
	utils::{
		BoolExt, IterStream,
		future::TryExtExt,
		stream::{BroadbandExt, ReadyExt},
	},
	warn,
};
use tuwunel_service::{
	Services,
	federation::feds::{Outcome, OutcomeExt, fanout_with},
	users::{add_signatures, parse_master_key, visible_signatures},
};

use super::{FailureMap, federation_failures, federation_opts};
use crate::RumaInline;

/// A query for the keys of any users, by one of ours or another server.
///
/// Other servers get an entry for every local user they name, while a client's
/// answer leaves out those nobody here knows.
pub struct Query<'a, F> {
	/// The local user asking, or none for another server.
	pub sender_user: Option<&'a UserId>,

	/// The devices asked about, all of a user's where the list is empty.
	pub device_keys: &'a DeviceLists,

	/// Whose signatures the answer includes beside each key owner's.
	pub allowed_signatures: F,

	/// Adds device names, which local users always see of each other.
	pub include_display_names: bool,

	/// Shortens the wait for each other server.
	pub timeout: Option<Duration>,
}

#[derive(Default)]
struct Keys {
	device_keys: DeviceKeyMap,
	master_keys: CrossSigningKeys,
	self_signing_keys: CrossSigningKeys,
	user_signing_keys: CrossSigningKeys,
	failures: FailureMap,
}

type DeviceLists = BTreeMap<OwnedUserId, Vec<OwnedDeviceId>>;
type DeviceKeyMap = BTreeMap<OwnedUserId, BTreeMap<OwnedDeviceId, Raw<DeviceKeys>>>;
type ServerDevices<'a> = HashMap<&'a ServerName, DeviceLists>;
type LocalDeviceUser<'a> = (&'a UserId, &'a Vec<OwnedDeviceId>);
type CrossSigningKeys = BTreeMap<OwnedUserId, Raw<CrossSigningKey>>;

/// # `POST /_matrix/client/r0/keys/query`
///
/// Get end-to-end encryption keys for the given users.
///
/// - Always fetches users from other servers over federation
/// - Gets master keys, self-signing keys, user signing keys and device keys.
/// - The master and self-signing keys contain signatures that the user is
///   allowed to see
pub(crate) async fn get_keys_route(
	State(services): State<crate::State>,
	body: RumaInline<get_keys::v3::Request>,
) -> Result<get_keys::v3::Response> {
	let sender_user = body.sender_user();

	let query = Query {
		sender_user: Some(sender_user),
		device_keys: &body.device_keys,
		allowed_signatures: |u: &UserId| u == sender_user,
		include_display_names: true,
		timeout: body.timeout,
	};

	get_keys_helper(&services, query).await
}

/// Queries device and cross-signing keys for the requested users.
///
/// Local users' keys are read here, and those of others asked of their servers
/// at the same time.
pub async fn get_keys_helper<F>(
	services: &Services,
	Query {
		sender_user,
		device_keys,
		allowed_signatures,
		include_display_names,
		timeout,
	}: Query<'_, F>,
) -> Result<get_keys::v3::Response>
where
	F: Fn(&UserId) -> bool + Send + Sync,
{
	let (local_users, remote_users): (Vec<LocalDeviceUser<'_>>, Vec<_>) = device_keys
		.iter()
		.map(|(uid, dids)| (uid.as_ref(), dids))
		.partition(|(user_id, _)| services.globals.user_is_local(user_id));

	let server: ServerDevices<'_> =
		remote_users
			.into_iter()
			.fold(HashMap::new(), |mut acc, (user_id, device_ids)| {
				acc.entry(user_id.server_name())
					.or_default()
					.insert(user_id.to_owned(), device_ids.clone());
				acc
			});

	let local = collect_local_keys(
		services,
		&local_users,
		sender_user,
		&allowed_signatures,
		include_display_names,
	);

	let federation = collect_federation_keys(services, server, &allowed_signatures, timeout);

	let (local, federation) = join(local, federation).await;
	Ok(local.merge(federation).into_response())
}

async fn collect_local_keys<F>(
	services: &Services,
	users: &[LocalDeviceUser<'_>],
	sender_user: Option<&UserId>,
	allowed_signatures: &F,
	include_display_names: bool,
) -> Keys
where
	F: Fn(&UserId) -> bool + Send + Sync,
{
	users
		.iter()
		.copied()
		.stream()
		.broad_then(async |(user_id, device_ids)| {
			collect_local_user_keys(
				services,
				user_id,
				device_ids,
				sender_user,
				allowed_signatures,
				include_display_names,
			)
			.await
		})
		.ready_fold(Keys::default(), Keys::merge)
		.await
}

async fn collect_local_user_keys<F>(
	services: &Services,
	user_id: &UserId,
	device_ids: &[OwnedDeviceId],
	sender_user: Option<&UserId>,
	allowed_signatures: &F,
	include_display_names: bool,
) -> Keys
where
	F: Fn(&UserId) -> bool + Send + Sync,
{
	let device_keys =
		collect_local_device_keys(services, user_id, device_ids, include_display_names);

	let master_key = services
		.users
		.get_master_key(user_id, allowed_signatures)
		.ok();

	let self_signing_key = services
		.users
		.get_self_signing_key(user_id, allowed_signatures)
		.ok();

	let user_signing_key = (Some(user_id) == sender_user)
		.then_async(|| services.users.get_user_signing_key(user_id).ok())
		.map(Option::flatten);

	let (device_keys, master_key, self_signing_key, user_signing_key) =
		join4(device_keys, master_key, self_signing_key, user_signing_key).await;

	if device_keys.is_empty()
		&& master_key.is_none()
		&& !is_known(services, sender_user, user_id).await
	{
		return Keys::default();
	}

	let owned = || user_id.to_owned();
	Keys {
		device_keys: BTreeMap::from([(owned(), device_keys)]),
		master_keys: master_key
			.map(|k| (owned(), k))
			.into_iter()
			.collect(),

		self_signing_keys: self_signing_key
			.map(|k| (owned(), k))
			.into_iter()
			.collect(),

		user_signing_keys: user_signing_key
			.map(|k| (owned(), k))
			.into_iter()
			.collect(),

		..Default::default()
	}
}

/// Whether the answer names a local user who has no keys.
///
/// Only a client's answer leaves an unknown user out. A room member without an
/// account keeps an empty entry, or Element's apps would wait five seconds
/// before each encrypted message. So does a name a bridge has yet to register,
/// or Element Web would encrypt a new direct chat with it.
async fn is_known(services: &Services, sender_user: Option<&UserId>, user_id: &UserId) -> bool {
	sender_user.is_none_or(|sender| sender == user_id)
		|| services.users.exists(user_id).await
		|| services
			.appservice
			.is_exclusive_user_id(user_id)
			.await
		|| in_any_room(services, user_id).await
}

async fn in_any_room(services: &Services, user_id: &UserId) -> bool {
	let memberships = services.state_cache.all_user_memberships(user_id);

	pin!(memberships)
		.next()
		.map(|membership| membership.is_some())
		.await
}

async fn collect_local_device_keys(
	services: &Services,
	user_id: &UserId,
	device_ids: &[OwnedDeviceId],
	include_display_names: bool,
) -> BTreeMap<OwnedDeviceId, Raw<DeviceKeys>> {
	let stream = if device_ids.is_empty() {
		services
			.users
			.all_device_ids(user_id)
			.map(ToOwned::to_owned)
			.left_stream()
	} else {
		device_ids.iter().cloned().stream().right_stream()
	};

	stream
		.broad_filter_map(async |device_id| {
			get_local_device_keys(services, user_id, &device_id, include_display_names)
				.await
				.map(|keys| (device_id, keys))
		})
		.collect()
		.await
}

async fn get_local_device_keys(
	services: &Services,
	user_id: &UserId,
	device_id: &DeviceId,
	include_display_names: bool,
) -> Option<Raw<DeviceKeys>> {
	let mut keys = services
		.users
		.get_device_keys(user_id, device_id)
		.await
		.ok()?;

	let metadata = services
		.users
		.get_device_metadata(user_id, device_id)
		.await
		.inspect_err(|e| debug_warn!(?user_id, ?device_id, "device metadata missing: {e}"))
		.ok()?;

	add_unsigned_device_display_name(&mut keys, metadata, include_display_names)
		.inspect_err(|e| debug_warn!(?user_id, ?device_id, "invalid device keys: {e}"))
		.ok()?;

	Some(keys)
}

async fn collect_federation_keys<F>(
	services: &Services,
	server: ServerDevices<'_>,
	allowed_signatures: &F,
	timeout: Option<Duration>,
) -> Keys
where
	F: Fn(&UserId) -> bool + Send + Sync,
{
	let requests = server
		.into_iter()
		.stream()
		.map(|(server, device_keys)| (server.to_owned(), FederationRequest { device_keys }));

	let outcomes = fanout_with(
		requests,
		async |server, request| {
			services
				.federation
				.execute_keys(&server, request)
				.await
		},
		federation_opts(services, timeout),
	)
	.broad_then(async |outcome| {
		process_federation_outcome(services, allowed_signatures, outcome).await
	});

	let (keys, faults) = outcomes.merge(Keys::default(), Keys::merge).await;

	Keys {
		failures: federation_failures("get_keys", faults).collect(),
		..keys
	}
}

async fn process_federation_outcome<F>(
	services: &Services,
	allowed_signatures: &F,
	outcome: Outcome<FederationResponse>,
) -> Outcome<Keys>
where
	F: Fn(&UserId) -> bool + Send + Sync,
{
	let Outcome { origin, elapsed, result } = outcome;
	let result = match result {
		| Err(fault) => Err(fault),
		| Ok(response) => {
			let response = retain_origin_users(&origin, response);
			let keys = process_federation_response(services, allowed_signatures, response).await;

			Ok(keys)
		},
	};

	Outcome { origin, elapsed, result }
}

/// Drops the keys of users who do not belong to the server that answered.
///
/// A server is only authoritative for its own users; any other entry, local
/// users included, would otherwise be stored or served as that user's keys.
fn retain_origin_users(
	origin: &ServerName,
	mut response: FederationResponse,
) -> FederationResponse {
	response
		.device_keys
		.retain(|user, _| user.server_name().eq(origin));

	response
		.master_keys
		.retain(|user, _| user.server_name().eq(origin));

	response
		.self_signing_keys
		.retain(|user, _| user.server_name().eq(origin));

	response
}

async fn process_federation_response<F>(
	services: &Services,
	allowed_signatures: &F,
	response: FederationResponse,
) -> Keys
where
	F: Fn(&UserId) -> bool + Send + Sync,
{
	let FederationResponse {
		master_keys,
		self_signing_keys,
		device_keys,
	} = response;

	let master_keys = master_keys
		.into_iter()
		.stream()
		.broad_filter_map(async |(user, master_key)| {
			merge_remote_master_key(services, allowed_signatures, &user, master_key)
				.await
				.inspect_err(|e| debug_warn!(?user, "skipping master key from federation: {e}"))
				.map(|raw| (user, raw))
				.ok()
		})
		.collect()
		.await;

	let self_signing_keys = retain_visible(self_signing_keys, |user, key| {
		visible_signatures(key, user, allowed_signatures).ok()
	});

	let device_keys = device_keys
		.into_iter()
		.map(|(user, devices)| {
			let devices = retain_visible(devices, |_, key| {
				visible_signatures(key, &user, allowed_signatures).ok()
			});

			(user, devices)
		})
		.collect();

	Keys {
		device_keys,
		master_keys,
		self_signing_keys,
		user_signing_keys: BTreeMap::new(),
		failures: BTreeMap::new(),
	}
}

fn retain_visible<Id, T, Visible>(
	mut keys: BTreeMap<Id, Raw<T>>,
	visible: Visible,
) -> BTreeMap<Id, Raw<T>>
where
	Id: Ord,
	Visible: Fn(&Id, &Raw<T>) -> Option<Raw<T>>,
{
	keys.retain(|id, key| {
		visible(id, key)
			.map(|visible| *key = visible)
			.is_some()
	});

	keys
}

/// Merges our cached signatures onto a remote-supplied master key.
///
/// The requester sees only the signatures they may, from either server. The
/// stored copy keeps every signature of our cached key. A failed store is
/// logged and leaves the returned copy as it is.
async fn merge_remote_master_key<F>(
	services: &Services,
	allowed_signatures: &F,
	user: &UserId,
	master_key_raw: Raw<CrossSigningKey>,
) -> Result<Raw<CrossSigningKey>>
where
	F: Fn(&UserId) -> bool + Send + Sync,
{
	let (row_key, _) = parse_master_key(user, &master_key_raw)?;
	let ours = services
		.users
		.get_key(&row_key, user, allowed_signatures)
		.await;

	services
		.users
		.store_remote_master_key(user, &master_key_raw)
		.await
		.inspect_err(|error| warn!(%user, %error, "Not storing a master key from federation."))
		.ok();

	let visible = visible_signatures(&master_key_raw, user, allowed_signatures)?;
	let merged = ours
		.and_then(|ours| add_signatures(user, &visible, &ours))
		.unwrap_or(visible);

	Ok(merged)
}

fn add_unsigned_device_display_name(
	keys: &mut Raw<DeviceKeys>,
	metadata: Device,
	include_display_names: bool,
) -> Result {
	let Some(display_name) = metadata
		.display_name
		.filter(|_| include_display_names)
	else {
		return Ok(());
	};

	let mut object = keys.deserialize_as_unchecked::<CanonicalJsonObject>()?;

	if let CanonicalJsonValue::Object(unsigned) = object
		.entry("unsigned".into())
		.or_insert_with(|| CanonicalJsonObject::default().into())
	{
		let display_name = CanonicalJsonValue::String(display_name.to_string());

		unsigned.insert("device_display_name".into(), display_name);
	}

	*keys = Raw::from_json(to_raw_value(&object)?);

	Ok(())
}

#[implement(Keys)]
fn merge(mut self, other: Self) -> Self {
	self.failures.extend(other.failures);
	self.device_keys.extend(other.device_keys);
	self.master_keys.extend(other.master_keys);
	self.self_signing_keys
		.extend(other.self_signing_keys);
	self.user_signing_keys
		.extend(other.user_signing_keys);
	self
}

#[implement(Keys)]
fn into_response(self) -> get_keys::v3::Response {
	get_keys::v3::Response {
		failures: self.failures,
		device_keys: self.device_keys,
		master_keys: self.master_keys,
		self_signing_keys: self.self_signing_keys,
		user_signing_keys: self.user_signing_keys,
	}
}

#[cfg(test)]
mod tests {
	use ruma::{server_name, user_id};
	use serde_json::json;

	use super::*;

	#[test]
	fn drops_keys_of_users_on_other_servers() {
		let remote = user_id!("@bob:remote.example");
		let users = [remote, user_id!("@alice:local.example"), user_id!("@carol:third.example")];
		let devices = |user: &UserId| (user.to_owned(), BTreeMap::new());
		let key = |user: &UserId| (user.to_owned(), Raw::from_json_value(&json!({})));
		let response = FederationResponse {
			device_keys: users.map(devices).into(),
			master_keys: users.map(key).into(),
			self_signing_keys: users.map(key).into(),
		};

		let response = retain_origin_users(server_name!("remote.example"), response);

		assert!(response.device_keys.keys().eq([remote]));
		assert!(response.master_keys.keys().eq([remote]));
		assert!(response.self_signing_keys.keys().eq([remote]));
	}
}
