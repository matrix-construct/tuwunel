//! Retrieval of cached and remote federation verify keys.
//!
//! Event signature requirements are translated into ruma public-key maps.
//! Individual keys can fall back from the cache to trusted notaries and the
//! origin server according to configuration.

use std::borrow::Borrow;

use futures::StreamExt;
use ruma::{
	CanonicalJsonObject, ServerName, ServerSigningKeyId, api::federation::discovery::VerifyKey,
	room_version_rules::RoomVersionRules, signatures::required_keys,
};
use tuwunel_core::{Err, Result, implement, utils::IterStream};

use super::{PubKeyMap, PubKeys, extract_key};

/// Resolves the public keys required to verify an event.
///
/// Invalid signature metadata returns an error. Fetch failures for individual
/// keys are omitted, so a successful result can still be a partial key map.
#[implement(super::Service)]
pub async fn get_event_keys(
	&self,
	object: &CanonicalJsonObject,
	version: &RoomVersionRules,
) -> Result<PubKeyMap> {
	let required = match required_keys(object, &version.signatures) {
		| Ok(required) => required,
		| Err(e) => {
			return Err!(BadServerResponse("Failed to determine keys required to verify: {e}"));
		},
	};

	let batch = required
		.iter()
		.map(|(s, ids)| (s.borrow(), ids.iter().map(Borrow::borrow)));

	Ok(self.get_pubkeys(batch).await)
}

/// Resolves the public keys held locally among those an event is signed with.
///
/// Unlike [`Self::get_event_keys`], this never fetches. A required server that
/// signed the event keeps its entry even when none of its keys is held, so
/// verification fails naming that server.
#[implement(super::Service)]
#[tracing::instrument(level = "trace", skip_all)]
pub(super) async fn stored_event_keys(
	&self,
	object: &CanonicalJsonObject,
	version: &RoomVersionRules,
) -> Result<PubKeyMap> {
	let keys = required_keys(object, &version.signatures)?
		.iter()
		.stream()
		.then(async |(server, key_ids)| {
			let pubkeys = self
				.stored_pubkeys_for(server, key_ids.iter().map(Borrow::borrow))
				.await;

			(server.to_string(), pubkeys)
		})
		.collect()
		.await;

	Ok(keys)
}

/// Selects the requested public keys of one server that are held locally.
///
/// The server's stored document is read once, however many keys are requested.
#[implement(super::Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn stored_pubkeys_for<'a, I>(&self, origin: &ServerName, key_ids: I) -> PubKeys
where
	I: Iterator<Item = &'a ServerSigningKeyId> + Send,
{
	let held = self.verify_keys_for(origin).await;

	key_ids
		.filter_map(|key_id| held.get_key_value(key_id))
		.map(|(key_id, verify_key)| (key_id.to_string(), verify_key.key.clone()))
		.collect()
}

/// Resolves public-key sets for a batch of servers and key IDs.
///
/// Every requested server is inserted, even when its key set is empty.
/// Individual key errors are suppressed by [`Self::get_pubkeys_for`].
#[implement(super::Service)]
pub async fn get_pubkeys<'a, S, K>(&self, batch: S) -> PubKeyMap
where
	S: Iterator<Item = (&'a ServerName, K)> + Send,
	K: Iterator<Item = &'a ServerSigningKeyId> + Send,
{
	let mut keys = PubKeyMap::new();
	for (server, key_ids) in batch {
		let pubkeys = self.get_pubkeys_for(server, key_ids).await;
		keys.insert(server.as_str().into(), pubkeys);
	}

	keys
}

/// Resolves the requested public keys for one server.
///
/// Keys that cannot be loaded or fetched are omitted, making the returned set
/// intentionally partial rather than failing the whole request.
#[implement(super::Service)]
pub async fn get_pubkeys_for<'a, I>(&self, origin: &ServerName, key_ids: I) -> PubKeys
where
	I: Iterator<Item = &'a ServerSigningKeyId> + Send,
{
	let mut keys = PubKeys::new();
	for key_id in key_ids {
		if let Ok(verify_key) = self.get_verify_key(origin, key_id).await {
			keys.insert(key_id.as_str().into(), verify_key.key);
		}
	}

	keys
}

/// Retrieves one current or retired verify key for a server.
///
/// The cache is checked first. Trusted notaries and the origin are then queried
/// in configured order, with origin requests disabled in notary-only mode.
#[implement(super::Service)]
pub async fn get_verify_key(
	&self,
	origin: &ServerName,
	key_id: &ServerSigningKeyId,
) -> Result<VerifyKey> {
	let notary_first = self
		.services
		.server
		.config
		.federation
		.keys
		.query_trusted_servers_first;

	let notary_only = self
		.services
		.server
		.config
		.federation
		.keys
		.only_query_trusted_servers;

	if let Some(result) = self.verify_keys_for(origin).await.remove(key_id) {
		return Ok(result);
	}

	if notary_first
		&& let Ok(result) = self
			.get_verify_key_from_notaries(origin, key_id)
			.await
	{
		return Ok(result);
	}

	if !notary_only
		&& let Ok(result) = self
			.get_verify_key_from_origin(origin, key_id)
			.await
	{
		return Ok(result);
	}

	if !notary_first
		&& let Ok(result) = self
			.get_verify_key_from_notaries(origin, key_id)
			.await
	{
		return Ok(result);
	}

	Err!(BadServerResponse(debug_error!(
		?key_id,
		?origin,
		"Failed to fetch federation signing-key"
	)))
}

/// Asks each trusted notary in turn for one of the origin's keys.
///
/// A notary may answer with documents for other servers; only those naming the
/// origin are cached or searched, as `server_request` requires of the origin's
/// own answer.
#[implement(super::Service)]
async fn get_verify_key_from_notaries(
	&self,
	origin: &ServerName,
	key_id: &ServerSigningKeyId,
) -> Result<VerifyKey> {
	for notary in &self
		.services
		.config
		.federation
		.keys
		.trusted_servers
	{
		let Ok(server_keys) = self.notary_request(notary, origin).await else {
			continue;
		};

		let found = server_keys
			.filter(|server_key| server_key.server_name.eq(origin))
			.stream()
			.fold(None, async |found, server_key| {
				let found = found.or_else(|| extract_key(&server_key, key_id));

				self.cache_signing_keys(server_key).await;
				found
			})
			.await;

		if let Some(result) = found {
			return Ok(result);
		}
	}

	Err!(Request(NotFound("Failed to fetch signing-key from notaries")))
}

#[implement(super::Service)]
async fn get_verify_key_from_origin(
	&self,
	origin: &ServerName,
	key_id: &ServerSigningKeyId,
) -> Result<VerifyKey> {
	if let Ok(server_key) = self.server_request(origin).await {
		let found = extract_key(&server_key, key_id);

		self.cache_signing_keys(server_key).await;

		if let Some(result) = found {
			return Ok(result);
		}
	}

	Err!(Request(NotFound("Failed to fetch signing-key from origin")))
}
