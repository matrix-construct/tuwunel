//! Federation requests for origin and notary signing-key documents.
//!
//! Notary queries include the configured minimum validity horizon and can be
//! split across bounded concurrent batches. Origin responses are checked to
//! ensure the returned server name matches the requested target.

use std::{collections::BTreeMap, fmt::Debug, iter::from_fn, mem::replace};

use futures::{StreamExt, TryFutureExt};
use ruma::{
	OwnedServerName, OwnedServerSigningKeyId, ServerName, ServerSigningKeyId,
	api::federation::discovery::{
		ServerSigningKeys, get_remote_server_keys,
		get_remote_server_keys_batch::{self, v2::QueryCriteria},
		get_server_keys,
	},
};
use tuwunel_core::{
	Err, Result, error, implement, info, trace,
	utils::stream::{IterStream, TryBroadbandExt, TryReadyExt},
};

/// The keys asked of a notary, by the server that signs with them.
///
/// Each server's key IDs map to how long the notary's copy must stay valid.
pub(super) type NotaryBatch =
	BTreeMap<OwnedServerName, BTreeMap<OwnedServerSigningKeyId, QueryCriteria>>;

/// Requests a batch of signing-key documents from one trusted notary.
///
/// The request is split by configured batch size and concurrency, of which a
/// zero counts as one. Malformed individual documents are skipped, while a
/// failed batch aborts the operation.
#[implement(super::Service)]
pub(super) async fn batch_notary_request<'a, S, K>(
	&self,
	notary: &ServerName,
	batch: S,
) -> Result<Vec<ServerSigningKeys>>
where
	S: Iterator<Item = (&'a ServerName, K)> + Send,
	K: Iterator<Item = &'a ServerSigningKeyId> + Send,
{
	use get_remote_server_keys_batch::v2::Request;

	let criteria = QueryCriteria {
		minimum_valid_until_ts: Some(self.minimum_valid_ts()),
	};

	let server_keys = batch.fold(NotaryBatch::new(), |mut batch, (server, key_ids)| {
		batch
			.entry(server.into())
			.or_default()
			.extend(key_ids.map(|key_id| (key_id.into(), criteria.clone())));

		batch
	});

	let total_keys = server_keys
		.values()
		.flat_map(|ids| ids.iter())
		.count();

	debug_assert!(total_keys > 0, "empty batch request to notary");

	let batch_max = self
		.services
		.server
		.config
		.federation
		.keys
		.trusted_server_batch_size;

	let batch_concurrency = self
		.services
		.server
		.config
		.federation
		.keys
		.trusted_server_batch_concurrency
		.max(1);

	split_batch(server_keys, batch_max)
		.stream()
		.enumerate()
		.map(|(i, server_keys)| {
			trace!(
				%i, %notary,
				requesting = ?server_keys.keys(),
				"Request to notary server."
			);

			info!(
				%notary,
				requesting = %server_keys.len(),
				"Sending request to notary server..."
			);

			Ok(Request { server_keys })
		})
		.broadn_and_then(batch_concurrency, |request| {
			self.services
				.federation
				.execute_synapse(notary, request)
		})
		.ready_try_fold(Vec::new(), |mut results, response| {
			let response = response
				.server_keys
				.into_iter()
				.map(|key| key.deserialize())
				.filter_map(Result::ok);

			trace!(
				%notary, ?response,
				"Response from notary server."
			);

			results.extend(response);

			info!(
				"Received {0} keys out of {1} from notary server so far...",
				results.len(),
				total_keys,
			);

			Ok(results)
		})
		.inspect_err(|e| {
			error!(
				?notary, %batch_max, %batch_concurrency, %total_keys,
				"Requesting keys from notary server failed: {e}",
			);
		})
		.await
}

/// Splits a notary request into batches of at most `size` servers.
///
/// A size of zero counts as one, and an empty request yields no batch.
pub(super) fn split_batch(
	mut batch: NotaryBatch,
	size: usize,
) -> impl Iterator<Item = NotaryBatch> + Send {
	from_fn(move || {
		let rest = batch
			.keys()
			.nth(size.max(1))
			.cloned()
			.map(|server| batch.split_off(&server))
			.unwrap_or_default();

		Some(replace(&mut batch, rest)).filter(|next| !next.is_empty())
	})
}

/// Requests signing-key documents for one target from a trusted notary.
///
/// The query requires the configured minimum validity horizon. Malformed
/// documents in an otherwise successful response are omitted from the iterator.
#[implement(super::Service)]
pub async fn notary_request(
	&self,
	notary: &ServerName,
	target: &ServerName,
) -> Result<impl Iterator<Item = ServerSigningKeys> + Clone + Debug + Send + use<>> {
	use get_remote_server_keys::v2::Request;

	let request = Request {
		server_name: target.into(),
		minimum_valid_until_ts: self.minimum_valid_ts(),
	};

	let response = self
		.services
		.federation
		.execute(notary, request)
		.await?
		.server_keys
		.into_iter()
		.map(|key| key.deserialize())
		.filter_map(Result::ok);

	Ok(response)
}

/// Requests the current signing-key document directly from its origin server.
///
/// The response must deserialize and name the requested target; a mismatched
/// `server_name` is rejected as a bad server response.
#[implement(super::Service)]
pub async fn server_request(&self, target: &ServerName) -> Result<ServerSigningKeys> {
	use get_server_keys::v2::Request;

	let server_signing_key = self
		.services
		.federation
		.execute(target, Request::new())
		.await
		.map(|response| response.server_key)
		.and_then(|key| key.deserialize().map_err(Into::into))?;

	if server_signing_key.server_name != target {
		return Err!(BadServerResponse(debug_warn!(
			requested = ?target,
			response = ?server_signing_key.server_name,
			"Server responded with bogus server_name"
		)));
	}

	Ok(server_signing_key)
}
