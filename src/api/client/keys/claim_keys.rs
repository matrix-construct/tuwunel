use std::{collections::BTreeMap, time::Duration};

use axum::extract::State;
use futures::{StreamExt, future::join};
use ruma::{
	OneTimeKeyAlgorithm, OwnedDeviceId, OwnedOneTimeKeyId, OwnedUserId, ServerName, UserId,
	api::{
		client::keys::claim_keys,
		federation::keys::claim_keys::v1::{
			Request as FederationRequest, Response as FederationResponse,
		},
	},
	encryption::OneTimeKey,
	serde::Raw,
};
use tuwunel_core::{
	Result,
	utils::{IterStream, result::NotFound, stream::BroadbandExt},
	warn,
};
use tuwunel_service::{
	Services,
	federation::feds::{OutcomeExt, fanout_with},
};

use super::{FailureMap, federation_failures, federation_opts};
use crate::RumaInline;

#[derive(Default)]
struct Claims {
	one_time_keys: OneTimeKeyMap,
	failures: FailureMap,
}

type RequestClaims = BTreeMap<OwnedUserId, Algorithms>;
type ServerClaims<'a> = BTreeMap<&'a ServerName, RequestClaims>;
type LocalClaim<'a> = (&'a UserId, &'a Algorithms);
type Algorithms = BTreeMap<OwnedDeviceId, OneTimeKeyAlgorithm>;
type OneTimeKeys = BTreeMap<OwnedOneTimeKeyId, Raw<OneTimeKey>>;
type OneTimeKeyMap = BTreeMap<OwnedUserId, BTreeMap<OwnedDeviceId, OneTimeKeys>>;

/// # `POST /_matrix/client/r0/keys/claim`
///
/// Claims one-time keys
pub(crate) async fn claim_keys_route(
	State(services): State<crate::State>,
	body: RumaInline<claim_keys::v3::Request>,
) -> Result<claim_keys::v3::Response> {
	claim_keys_helper(&services, &body.one_time_keys, body.timeout).await
}

/// Claims one-time keys for the requested users and devices.
///
/// Local claims and federated claims are combined into one response. A timeout
/// shortens the wait for each remote server.
pub async fn claim_keys_helper(
	services: &Services,
	one_time_keys_input: &RequestClaims,
	timeout: Option<Duration>,
) -> Result<claim_keys::v3::Response> {
	let (local_users, remote_users): (Vec<_>, Vec<_>) = one_time_keys_input
		.iter()
		.map(|(uid, map)| (uid.as_ref(), map))
		.partition(|(user_id, _)| services.globals.user_is_local(user_id));

	let server: ServerClaims<'_> =
		remote_users
			.into_iter()
			.fold(BTreeMap::new(), |mut acc, (user_id, map)| {
				acc.entry(user_id.server_name())
					.or_default()
					.insert(user_id.to_owned(), map.clone());
				acc
			});

	let local = collect_local_one_time_keys(services, &local_users);
	let federation = collect_federation_one_time_keys(services, server, timeout);

	let (local, federation) = join(local, federation).await;
	let merged = local.merge(federation);

	Ok(claim_keys::v3::Response {
		failures: merged.failures,
		one_time_keys: merged.one_time_keys,
	})
}

async fn collect_local_one_time_keys(services: &Services, users: &[LocalClaim<'_>]) -> Claims {
	let claim_one_time_key = async |(user_id, device_id, algorithm)| {
		services
			.users
			.claim_one_time_key(user_id, device_id, algorithm)
			.await
			.present()
			.inspect_err(|error| {
				warn!(%user_id, %device_id, %error, "Omitting a device whose key claim failed.");
			})
			.ok()
			.flatten()
			.map(|key| (device_id.to_owned(), [key].into()))
	};

	let one_time_keys = users
		.iter()
		.copied()
		.stream()
		.broad_filter_map(async |(user_id, requested)| {
			let device_keys: BTreeMap<_, _> = requested
				.iter()
				.stream()
				.map(|(device_id, algorithm)| (user_id, device_id.as_ref(), algorithm))
				.filter_map(claim_one_time_key)
				.collect()
				.await;

			// Omit a depleted user entirely; Synapse returns no entry, not an empty map.
			(!device_keys.is_empty()).then(|| (user_id.to_owned(), device_keys))
		})
		.collect()
		.await;

	Claims { one_time_keys, ..Default::default() }
}

async fn collect_federation_one_time_keys(
	services: &Services,
	server: ServerClaims<'_>,
	timeout: Option<Duration>,
) -> Claims {
	let requests = server
		.into_iter()
		.stream()
		.map(|(server, one_time_keys)| (server.to_owned(), FederationRequest { one_time_keys }));

	let outcomes = fanout_with(
		requests,
		async |server, request| {
			let response = services
				.federation
				.execute_keys(&server, request)
				.await?;

			Ok(retain_origin_users(&server, response))
		},
		federation_opts(services, timeout),
	);

	let (claims, faults) = outcomes
		.merge(Claims::default(), |mut claims, response: FederationResponse| {
			claims
				.one_time_keys
				.extend(response.one_time_keys);

			claims
		})
		.await;

	Claims {
		failures: federation_failures("claim_keys", faults).collect(),
		..claims
	}
}

/// Drops the one-time keys of users who do not belong to the server that
/// answered.
///
/// A server is only authoritative for its own users; any other entry, local
/// users included, would otherwise replace that user's keys in the response.
fn retain_origin_users(
	origin: &ServerName,
	mut response: FederationResponse,
) -> FederationResponse {
	response
		.one_time_keys
		.retain(|user, _| user.server_name().eq(origin));

	response
}

impl Claims {
	fn merge(mut self, other: Self) -> Self {
		self.one_time_keys.extend(other.one_time_keys);
		self.failures.extend(other.failures);
		self
	}
}

#[cfg(test)]
mod tests {
	use ruma::{server_name, user_id};

	use super::*;

	#[test]
	fn drops_one_time_keys_of_users_on_other_servers() {
		let remote = user_id!("@bob:remote.example");
		let users = [remote, user_id!("@alice:local.example"), user_id!("@carol:third.example")];
		let one_time_keys = users.map(|user| (user.to_owned(), BTreeMap::new()));
		let response = FederationResponse::new(one_time_keys.into());
		let response = retain_origin_users(server_name!("remote.example"), response);

		assert!(response.one_time_keys.keys().eq([remote]));
	}
}
