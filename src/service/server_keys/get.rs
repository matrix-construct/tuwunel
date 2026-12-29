//! Retrieval of cached and remote federation verify keys.
//!
//! Event signature requirements are translated into ruma public-key maps.
//! Individual keys can fall back from the cache to trusted notaries and the
//! origin server according to configuration.

use std::borrow::Borrow;

use futures::{StreamExt, TryFutureExt};
use ruma::{
	CanonicalJsonObject, ServerName, ServerSigningKeyId, api::federation::discovery::VerifyKey,
	room_version_rules::RoomVersionRules, serde::Base64, signatures::required_keys,
};
use tuwunel_core::{Err, Result, at, boxed, err, implement, utils::IterStream};

use super::{PubKeyMap, PubKeys, Source, extract_key, take_current_key};

/// Resolves the public keys required to verify an event.
///
/// Invalid signature metadata returns an error. A server's keys are fetched only
/// when the event lists none that is held, and a key that is not found is
/// omitted, so a successful result can still be a partial key map.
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
/// Every requested server is inserted, even when its key set is empty. Each
/// server uses the lookup policy of [`Self::get_pubkeys_for`].
#[implement(super::Service)]
pub async fn get_pubkeys<'a, S, K>(&self, batch: S) -> PubKeyMap
where
	S: Iterator<Item = (&'a ServerName, K)> + Send,
	K: Iterator<Item = &'a ServerSigningKeyId> + Clone + Send,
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
/// The keys held locally are returned alone, since one good signature from a
/// server is enough. Only when none is held are the server's keys fetched, once
/// for the whole request, as every answer brings all the keys the server
/// publishes. Keys not found are omitted, making the returned set intentionally
/// partial rather than failing the whole request.
#[implement(super::Service)]
pub async fn get_pubkeys_for<'a, I>(&self, origin: &ServerName, key_ids: I) -> PubKeys
where
	I: Iterator<Item = &'a ServerSigningKeyId> + Clone + Send,
{
	let held = self
		.stored_pubkeys_for(origin, key_ids.clone())
		.await;

	if !held.is_empty() {
		return held;
	}

	let Some(first) = key_ids.clone().next() else {
		return held;
	};

	// Added by hand, so a key whose cache write failed still counts.
	let fetched = self
		.get_verify_key(origin, first)
		.await
		.map(|verify_key| (first.to_string(), verify_key.key));

	let stored = self.stored_pubkeys_for(origin, key_ids).await;

	with_fetched(stored, fetched)
}

fn with_fetched(mut keys: PubKeys, fetched: Result<(String, Base64)>) -> PubKeys {
	keys.extend(fetched);
	keys
}

/// Retrieves the verify key for a request a server signed, if still in use.
///
/// A retired key verifies only events. Its server may take it back into use,
/// so the server's keys are fetched before a request is refused.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip(self))]
pub async fn get_request_key(
	&self,
	origin: &ServerName,
	key_id: &ServerSigningKeyId,
) -> Result<VerifyKey> {
	if let Some(key) = self.current_key(origin, key_id).await {
		return Ok(key);
	}

	let (_, source) = self.fetch_verify_key(origin, key_id).await?;
	let keys = &self.services.server.config.federation.keys;
	let origin_unasked = source == Source::Notary
		&& keys.query_trusted_servers_first
		&& !keys.only_query_trusted_servers;

	// A notary answered, but only the server itself takes a key back.
	if origin_unasked && self.current_key(origin, key_id).await.is_none() {
		self.get_verify_key_from_origin(origin, key_id)
			.await
			.ok();
	}

	let retired = || {
		err!(BadServerResponse(debug_error!(
			?key_id,
			?origin,
			"Federation signing-key is no longer in use"
		)))
	};

	self.current_key(origin, key_id)
		.await
		.ok_or_else(retired)
}

/// Selects a key held locally that its server has not retired.
///
/// A document that cannot be read holds no key, and our own active key counts
/// without one.
#[implement(super::Service)]
#[tracing::instrument(level = "trace", skip(self))]
async fn current_key(
	&self,
	origin: &ServerName,
	key_id: &ServerSigningKeyId,
) -> Option<VerifyKey> {
	if self.services.globals.server_is_ours(origin)
		&& let Some(active) = self.verify_keys.get(key_id)
	{
		return Some(active.clone());
	}

	self.signing_keys_for(origin)
		.await
		.ok()
		.and_then(|keys| take_current_key(keys, key_id))
}

/// Retrieves one current or retired verify key for a server.
///
/// The cache is checked first, then the key is fetched.
#[implement(super::Service)]
pub async fn get_verify_key(
	&self,
	origin: &ServerName,
	key_id: &ServerSigningKeyId,
) -> Result<VerifyKey> {
	if let Some(result) = self.verify_keys_for(origin).await.remove(key_id) {
		return Ok(result);
	}

	self.fetch_verify_key(origin, key_id)
		.map_ok(at!(0))
		.await
}

/// Fetches one current or retired verify key of a server and names its source.
///
/// Trusted notaries and the origin are queried in configured order, with origin
/// requests disabled in notary-only mode. Every document received is cached.
#[implement(super::Service)]
// query-depth firewall
#[boxed]
#[tracing::instrument(level = "debug", skip(self))]
async fn fetch_verify_key(
	&self,
	origin: &ServerName,
	key_id: &ServerSigningKeyId,
) -> Result<(VerifyKey, Source)> {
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

	if notary_first
		&& let Ok(key) = self
			.get_verify_key_from_notaries(origin, key_id)
			.await
	{
		return Ok((key, Source::Notary));
	}

	if !notary_only
		&& let Ok(key) = self
			.get_verify_key_from_origin(origin, key_id)
			.await
	{
		return Ok((key, Source::Origin));
	}

	if !notary_first
		&& let Ok(key) = self
			.get_verify_key_from_notaries(origin, key_id)
			.await
	{
		return Ok((key, Source::Notary));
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

				self.cache_signing_keys(server_key, Source::Notary)
					.await;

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

		self.cache_signing_keys(server_key, Source::Origin)
			.await;

		if let Some(result) = found {
			return Ok(result);
		}
	}

	Err!(Request(NotFound("Failed to fetch signing-key from origin")))
}
