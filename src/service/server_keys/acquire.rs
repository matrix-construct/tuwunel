//! Best-effort acquisition of missing federation verify keys.
//!
//! Requests are deduplicated by server and key ID, checked against local
//! storage, and then sent to origins and trusted notaries in configured order.
//! Missing keys are logged rather than returned to callers as an error.

use std::{
	borrow::Borrow,
	collections::{BTreeMap, BTreeSet},
	time::Duration,
};

use futures::{StreamExt, stream::FuturesUnordered};
use ruma::{
	CanonicalJsonObject, OwnedServerName, OwnedServerSigningKeyId, ServerName,
	ServerSigningKeyId, api::federation::discovery::ServerSigningKeys, serde::Raw,
};
use serde_json::value::RawValue as RawJsonValue;
use tokio::time::{Instant, timeout_at};
use tuwunel_core::{
	debug, debug_error, debug_warn, error, implement, info, result::FlatOk, trace,
	utils::IterStream, warn,
};

use super::{Source, key_exists};

type Batch = BTreeMap<OwnedServerName, Vec<OwnedServerSigningKeyId>>;

/// Acquires the signing keys referenced by a collection of raw events.
///
/// Signature maps are grouped and deduplicated before acquisition. Events with
/// malformed JSON or unreadable signature fields are silently skipped.
#[implement(super::Service)]
pub async fn acquire_events_pubkeys<'a, I>(&self, events: I)
where
	I: Iterator<Item = &'a Box<RawJsonValue>> + Send,
{
	type Batch = BTreeMap<OwnedServerName, BTreeSet<OwnedServerSigningKeyId>>;
	type Signatures = BTreeMap<OwnedServerName, BTreeMap<OwnedServerSigningKeyId, String>>;

	let mut batch = Batch::new();
	events
		.cloned()
		.map(Raw::<CanonicalJsonObject>::from_json)
		.map(|event| event.get_field::<Signatures>("signatures"))
		.filter_map(FlatOk::flat_ok)
		.flat_map(IntoIterator::into_iter)
		.for_each(|(server, sigs)| {
			batch
				.entry(server)
				.or_default()
				.extend(sigs.into_keys());
		});

	let batch = batch
		.iter()
		.map(|(server, keys)| (server.borrow(), keys.iter().map(Borrow::borrow)));

	self.acquire_pubkeys(batch).await;
}

/// Best-effort acquires a batch of server signing keys into the local cache.
///
/// Local storage is checked first, then origins and trusted notaries are tried
/// according to configuration. The method returns no status; keys still missing
/// after all allowed sources are logged.
#[implement(super::Service)]
pub async fn acquire_pubkeys<'a, S, K>(&self, batch: S)
where
	S: Iterator<Item = (&'a ServerName, K)> + Send + Clone,
	K: Iterator<Item = &'a ServerSigningKeyId> + Send + Clone,
{
	let notary_only = self
		.services
		.config
		.federation
		.keys
		.only_query_trusted_servers;

	let notary_first_always = self
		.services
		.config
		.federation
		.keys
		.query_trusted_servers_first;

	let notary_first_on_join = self
		.services
		.config
		.federation
		.keys
		.query_trusted_servers_first_on_join;

	let requested_servers = batch.clone().count();
	let requested_keys = batch
		.clone()
		.flat_map(|(_, key_ids)| key_ids)
		.count();

	debug!("acquire {requested_keys} keys from {requested_servers}");

	let mut missing = self.acquire_locals(batch).await;
	let mut missing_keys = keys_count(&missing);
	let mut missing_servers = missing.len();
	if missing_servers == 0 {
		return;
	}

	info!("{missing_keys} keys for {missing_servers} servers will be acquired");

	if notary_first_always || notary_first_on_join {
		missing = self.acquire_notary(missing.into_iter()).await;
		missing_keys = keys_count(&missing);
		missing_servers = missing.len();
		if missing_keys == 0 {
			return;
		}

		warn!(
			"missing {missing_keys} keys for {missing_servers} servers from all notaries first"
		);
	}

	if !notary_only {
		missing = self.acquire_origins(missing.into_iter()).await;
		missing_keys = keys_count(&missing);
		missing_servers = missing.len();
		if missing_keys == 0 {
			return;
		}

		debug_warn!("missing {missing_keys} keys for {missing_servers} servers unreachable");
	}

	if !notary_first_always && !notary_first_on_join {
		missing = self.acquire_notary(missing.into_iter()).await;
		missing_keys = keys_count(&missing);
		missing_servers = missing.len();
		if missing_keys == 0 {
			return;
		}

		debug_warn!(
			"still missing {missing_keys} keys for {missing_servers} servers from all notaries."
		);
	}

	if missing_keys > 0 {
		warn!(
			"did not obtain {missing_keys} keys for {missing_servers} servers out of \
			 {requested_keys} total keys for {requested_servers} total servers."
		);
	}

	for (server, key_ids) in missing {
		debug_warn!(?server, ?key_ids, "missing");
	}
}

#[implement(super::Service)]
async fn acquire_locals<'a, S, K>(&self, batch: S) -> Batch
where
	S: Iterator<Item = (&'a ServerName, K)> + Send,
	K: Iterator<Item = &'a ServerSigningKeyId> + Send,
{
	let mut missing = Batch::new();
	for (server, key_ids) in batch {
		for key_id in key_ids {
			if !self.verify_key_exists(server, key_id).await {
				missing
					.entry(server.into())
					.or_default()
					.push(key_id.into());
			}
		}
	}

	missing
}

#[implement(super::Service)]
async fn acquire_origins<I>(&self, batch: I) -> Batch
where
	I: Iterator<Item = (OwnedServerName, Vec<OwnedServerSigningKeyId>)> + Send,
{
	let timeout = Instant::now()
		.checked_add(Duration::from_secs(45))
		.expect("timeout overflows");

	let mut requests: FuturesUnordered<_> = batch
		.map(|(origin, key_ids)| self.acquire_origin(origin, key_ids, timeout))
		.collect();

	let mut missing = Batch::new();
	while let Some((origin, key_ids)) = requests.next().await {
		if !key_ids.is_empty() {
			missing.insert(origin, key_ids);
		}
	}

	missing
}

#[implement(super::Service)]
async fn acquire_origin(
	&self,
	origin: OwnedServerName,
	key_ids: Vec<OwnedServerSigningKeyId>,
	timeout: Instant,
) -> (OwnedServerName, Vec<OwnedServerSigningKeyId>) {
	let key_ids = match timeout_at(timeout, self.server_request(&origin)).await {
		| Err(e) => {
			debug_warn!(?origin, error = %e, "Request for server keys timed out");
			key_ids
		},
		| Ok(Err(e)) => {
			debug_error!(?origin, error = %e, "Request for server keys failed");
			key_ids
		},
		| Ok(Ok(server_keys)) => {
			trace!(
				%origin,
				?key_ids,
				?server_keys,
				"received server_keys"
			);

			let key_ids = key_ids
				.into_iter()
				.filter(|key_id| !key_exists(&server_keys, key_id))
				.collect();

			self.cache_signing_keys(server_keys, Source::Origin)
				.await;

			key_ids
		},
	};

	(origin, key_ids)
}

/// Asks trusted servers in turn for the keys in `batch` and returns any keys
/// still missing.
///
/// The servers after one that answers for the last missing key are not asked.
#[implement(super::Service)]
pub(super) async fn acquire_notary<I>(&self, batch: I) -> Batch
where
	I: Iterator<Item = (OwnedServerName, Vec<OwnedServerSigningKeyId>)> + Send,
{
	let mut missing: Batch = batch.collect();

	for notary in &self
		.services
		.config
		.federation
		.keys
		.trusted_servers
	{
		if missing.is_empty() {
			break;
		}

		let missing_keys = keys_count(&missing);
		let missing_servers = missing.len();
		debug!(
			"Asking notary {notary} for {missing_keys} missing keys from {missing_servers} \
			 servers"
		);

		let batch = missing
			.iter()
			.map(|(server, keys)| (server.borrow(), keys.iter().map(Borrow::borrow)));

		match self.batch_notary_request(notary, batch).await {
			| Err(e) => error!("Failed to contact notary {notary:?}: {e}"),
			| Ok(results) => missing = self.acquire_notary_result(missing, results).await,
		}
	}

	missing
}

/// Caches the key documents of a notary's answer and returns the batch without
/// the keys they hold.
///
/// A notary may answer with documents for servers it was not asked about; only
/// those naming a server in `missing` are cached, as `server_request` requires
/// of the origin's own answer. A server leaves the batch only after the whole
/// answer is read, so each of its documents is cached.
#[implement(super::Service)]
pub(super) async fn acquire_notary_result<Answer>(&self, missing: Batch, answer: Answer) -> Batch
where
	Answer: IntoIterator<Item = ServerSigningKeys, IntoIter: Send> + Send,
{
	let missing = answer
		.stream()
		.fold(missing, async |missing, server_keys| {
			let (missing, asked) = without_held(missing, &server_keys);

			if asked {
				self.cache_signing_keys(server_keys, Source::Notary)
					.await;
			}

			missing
		})
		.await;

	without_satisfied(missing)
}

/// The batch without the keys a document holds, and whether the batch names the
/// document's server at all.
///
/// A server with no key left stays, so that a further document for it still
/// counts as asked for.
fn without_held(mut missing: Batch, server_keys: &ServerSigningKeys) -> (Batch, bool) {
	let asked = missing
		.get_mut(&server_keys.server_name)
		.map(|key_ids| key_ids.retain(|key_id| !key_exists(server_keys, key_id)))
		.is_some();

	(missing, asked)
}

fn without_satisfied(mut missing: Batch) -> Batch {
	missing.retain(|_, key_ids| !key_ids.is_empty());
	missing
}

fn keys_count(batch: &Batch) -> usize {
	batch
		.values()
		.flat_map(|key_ids| key_ids.iter())
		.count()
}
