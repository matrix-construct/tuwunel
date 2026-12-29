//! Federation signing-key storage, acquisition, signing, and verification.
//!
//! The service loads the local Ed25519 identity, caches remote current and old
//! verify keys, fetches missing keys from origins or configured notaries, and
//! supplies the cryptographic operations used by federation event handling.

mod acquire;
mod get;
mod keypair;
mod request;
mod sign;
#[cfg(test)]
mod tests;
mod verify;

use std::{collections::BTreeMap, mem::take, sync::Arc, time::Duration};

use ruma::{
	MilliSecondsSinceUnixEpoch, OwnedServerSigningKeyId, ServerName, ServerSigningKeyId,
	api::federation::discovery::{OldVerifyKey, ServerSigningKeys, VerifyKey},
	signatures::{Ed25519KeyPair, PublicKeyMap, PublicKeySet},
};
use tuwunel_core::{
	Result, err, implement,
	result::{LogErr, NotFound},
	utils::timepoint_from_now,
};
use tuwunel_database::{Deserialized, Json, Map};

/// Manages the local signing identity and cached remote verification keys.
///
/// Cached keys are retained by key ID without enforcing `valid_until_ts` on
/// reads. Missing keys can be acquired from remote origins or trusted notaries.
pub struct Service {
	keypair: Box<Ed25519KeyPair>,
	verify_keys: VerifyKeys,
	minimum_valid: Duration,
	services: Arc<crate::services::OnceServices>,
	db: Data,
}

struct Data {
	server_signingkeys: Arc<Map>,
}

/// Verify keys indexed by Matrix server signing-key ID.
///
/// Current and retired keys can be merged into this representation for event
/// verification.
pub type VerifyKeys = BTreeMap<OwnedServerSigningKeyId, VerifyKey>;

type OldVerifyKeys = BTreeMap<OwnedServerSigningKeyId, OldVerifyKey>;

/// Who a signing-key document was fetched from.
///
/// Only the owner of a retired key can take it back into use.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Source {
	/// The server that owns the keys.
	Origin,

	/// A notary, which may still hold documents the owner has replaced.
	Notary,
}

/// Public keys grouped first by server name and then by key ID.
///
/// This is the map shape accepted by ruma's signature verification helpers.
pub type PubKeyMap = PublicKeyMap;

/// Public keys for one server, indexed by textual key ID.
///
/// Values contain the decoded public-key material expected by ruma.
pub type PubKeys = PublicKeySet;

impl crate::Service for Service {
	fn build(args: &crate::Args<'_>) -> Result<Arc<Self>> {
		let minimum_valid = Duration::from_hours(1);

		let (keypair, verify_keys) = keypair::init(args.db)?;
		debug_assert!(verify_keys.len() == 1, "only one active verify_key supported");

		Ok(Arc::new(Self {
			keypair,
			verify_keys,
			minimum_valid,
			services: args.services.clone(),
			db: Data {
				server_signingkeys: args.db["server_signingkeys"].clone(),
			},
		}))
	}

	fn name(&self) -> &str { crate::service::make_name(std::module_path!()) }
}

/// Returns the local Ed25519 signing keypair.
///
/// The keypair is loaded or generated when the service is built and remains
/// fixed for the service lifetime.
#[implement(Service)]
#[inline]
#[must_use]
pub fn keypair(&self) -> &Ed25519KeyPair { &self.keypair }

/// Returns the signing-key ID for the active local verify key.
///
/// This delegates to [`Self::active_verify_key`] and therefore panics if the
/// service was initialized without an active key.
#[implement(Service)]
#[inline]
#[must_use]
pub fn active_key_id(&self) -> &ServerSigningKeyId { self.active_verify_key().0 }

/// Returns the active local signing-key ID and verify key.
///
/// Initialization normally supplies exactly one entry. A missing entry panics,
/// and debug builds also assert that no second active key exists.
#[implement(Service)]
#[inline]
#[must_use]
pub fn active_verify_key(&self) -> (&ServerSigningKeyId, &VerifyKey) {
	debug_assert!(self.verify_keys.len() <= 1, "more than one active verify_key");
	self.verify_keys
		.iter()
		.next()
		.map(|(id, key)| (id.as_ref(), key))
		.expect("missing active verify_key")
}

/// Caches a fetched signing-key document as far as the database allows.
///
/// A failed merge is logged and the caller carries on. A lookup of one key still
/// returns the key it fetched, but a key fetched in a batch is lost with the
/// merge, since batch verification reads only stored keys.
#[implement(Service)]
async fn cache_signing_keys(&self, new_keys: ServerSigningKeys, source: Source) {
	self.add_signing_keys(new_keys, source)
		.await
		.log_err()
		.ok();
}

/// Merges a fetched signing-key document into the local cache.
///
/// Only current and old verify-key maps are retained from the incoming document;
/// its signatures and validity timestamp are not preserved. The read, merge,
/// and write sequence is not atomic.
///
/// A new document is started when none is stored or the stored one does not
/// decode. A failed read fails the merge and leaves the stored keys in place.
#[implement(Service)]
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		origin = %new_keys.server_name,
	),
)]
async fn add_signing_keys(&self, new_keys: ServerSigningKeys, source: Source) -> Result {
	let origin = &new_keys.server_name;
	let stored = self
		.db
		.server_signingkeys
		.get(origin)
		.await
		.present()
		.map_err(|error| err!("Reading the stored signing keys of {origin}: {error}"))?
		.and_then(|stored| stored.deserialized().ok())
		.unwrap_or_else(|| {
			ServerSigningKeys::new(origin.clone(), MilliSecondsSinceUnixEpoch::now())
		});

	let keys = merge_keys(stored, new_keys.verify_keys, new_keys.old_verify_keys, source);

	self.db
		.server_signingkeys
		.raw_put(origin, Json(&keys));

	Ok(())
}

/// Merges a fetched document into the stored one, keeping each key either
/// current or retired.
///
/// A key listed as retired is retired, whatever else lists it as current. Only
/// its owner takes it back into use, since a notary may still hold a document
/// from before the key was retired.
fn merge_keys(
	mut keys: ServerSigningKeys,
	verify_keys: VerifyKeys,
	old_verify_keys: OldVerifyKeys,
	source: Source,
) -> ServerSigningKeys {
	if source == Source::Origin {
		keys.old_verify_keys
			.retain(|key_id, _| !verify_keys.contains_key(key_id));
	}

	keys.verify_keys.extend(verify_keys);
	keys.old_verify_keys.extend(old_verify_keys);

	keys.verify_keys
		.retain(|key_id, _| !keys.old_verify_keys.contains_key(key_id));

	keys
}

/// Checks whether a server's current or retired verify key is held locally.
///
/// This server's active key counts without a stored copy, and any other key
/// only when stored, without evaluating the stored document's validity
/// interval. A document that cannot be read or decoded holds no key, as for
/// [`Self::verify_keys_for`], so acquisition and verification agree on which
/// keys are held.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
pub async fn verify_key_exists(&self, origin: &ServerName, key_id: &ServerSigningKeyId) -> bool {
	let ours =
		self.services.globals.server_is_ours(origin) && self.verify_keys.contains_key(key_id);

	ours || self
		.signing_keys_for(origin)
		.await
		.is_ok_and(|keys| key_exists(&keys, key_id))
}

/// Returns all cached verify keys usable for a server.
///
/// Retired keys are converted and merged with current keys. Storage errors are
/// suppressed to an empty map, and the local active key is added for our names.
#[implement(Service)]
pub async fn verify_keys_for(&self, origin: &ServerName) -> VerifyKeys {
	let mut keys = self
		.signing_keys_for(origin)
		.await
		.map(|keys| merge_old_keys(keys).verify_keys)
		.unwrap_or(BTreeMap::new());

	if self.services.globals.server_is_ours(origin) {
		keys.extend(self.verify_keys.clone());
	}

	keys
}

/// Loads the cached signing-key document for a server.
///
/// The returned document reflects the service's merged cache representation;
/// reads do not enforce `valid_until_ts`. Acquisition currently preserves key
/// maps but not incoming document signatures or validity metadata.
#[implement(Service)]
pub async fn signing_keys_for(&self, origin: &ServerName) -> Result<ServerSigningKeys> {
	self.db
		.server_signingkeys
		.get(origin)
		.await
		.deserialized()
}

#[implement(Service)]
fn minimum_valid_ts(&self) -> MilliSecondsSinceUnixEpoch {
	let timepoint =
		timepoint_from_now(self.minimum_valid).expect("SystemTime should not overflow");

	MilliSecondsSinceUnixEpoch::from_system_time(timepoint).expect("UInt should not overflow")
}

fn merge_old_keys(mut keys: ServerSigningKeys) -> ServerSigningKeys {
	let old_keys = take(&mut keys.old_verify_keys)
		.into_iter()
		.map(|(key_id, old)| (key_id, VerifyKey::new(old.key)));

	keys.verify_keys.extend(old_keys);

	keys
}

fn extract_key(keys: &ServerSigningKeys, key_id: &ServerSigningKeyId) -> Option<VerifyKey> {
	keys.verify_keys.get(key_id).cloned().or_else(|| {
		keys.old_verify_keys
			.get(key_id)
			.map(|old| VerifyKey::new(old.key.clone()))
	})
}

/// Takes a key out of a document unless the document lists it as retired.
///
/// Documents stored by earlier versions may list one key both ways.
fn take_current_key(
	mut keys: ServerSigningKeys,
	key_id: &ServerSigningKeyId,
) -> Option<VerifyKey> {
	keys.verify_keys
		.remove(key_id)
		.filter(|_| !keys.old_verify_keys.contains_key(key_id))
}

fn key_exists(keys: &ServerSigningKeys, key_id: &ServerSigningKeyId) -> bool {
	keys.verify_keys.contains_key(key_id) || keys.old_verify_keys.contains_key(key_id)
}
