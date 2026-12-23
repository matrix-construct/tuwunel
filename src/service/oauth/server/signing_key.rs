use aws_lc_rs::signature::{self, EcdsaKeyPair};
use serde::{Deserialize, Serialize};
use tuwunel_core::{Result, err, info, result::AndThenRef, utils};
use tuwunel_database::{Cbor, Map, deserialize_from_slice};

#[derive(Deserialize, Serialize)]
pub(super) struct SigningKey {
	pub(super) key_id: String,
	pub(super) key_der: Vec<u8>,
}

pub(super) const SIGNING_KEY_DB_KEY: &str = "oidc_signing_key";

/// Loads the OIDC signing key, generating and storing one when there is none.
///
/// A failed read or an undecodable row fails the load and keeps the row as
/// stored, so a fault never replaces the key.
pub(super) fn init_signing_key(signingkey: &Map) -> Result<SigningKey> {
	adopt_signing_key(signingkey, signingkey.get_blocking(SIGNING_KEY_DB_KEY))
}

/// Adopts the key `read` from `signingkey`, or generates one when it is absent.
///
/// Only the database's absent-key error generates: an I/O fault, even one
/// reporting a file not found, propagates.
pub(super) fn adopt_signing_key<Bytes>(
	signingkey: &Map,
	read: Result<Bytes>,
) -> Result<SigningKey>
where
	Bytes: AsRef<[u8]>,
{
	match read {
		| Err(error) if error.is_missing() => generate_signing_key(signingkey),
		| read => read.and_then(|bytes| load_signing_key(bytes.as_ref())),
	}
}

fn generate_signing_key(signingkey: &Map) -> Result<SigningKey> {
	let alg = &signature::ECDSA_P256_SHA256_FIXED_SIGNING;
	let key_id = utils::random_string(16);
	let pkcs8 = EcdsaKeyPair::generate(alg)
		.and_then_ref(EcdsaKeyPair::to_pkcs8v1)
		.map_err(|e| err!(error!("Failed to generate ECDSA key: {e}")))?;

	let key = SigningKey { key_der: pkcs8.as_ref().to_vec(), key_id };

	signingkey.raw_put(SIGNING_KEY_DB_KEY, Cbor(&key));
	info!(key_id = ?key.key_id, "Generated new OIDC signing key");

	Ok(key)
}

fn load_signing_key(bytes: &[u8]) -> Result<SigningKey> {
	let Cbor(key): Cbor<SigningKey> = deserialize_from_slice(bytes)
		.map_err(|e| err!(error!(error = %e, "Failed to decode the stored OIDC signing key")))?;

	info!(key_id = ?key.key_id, "Loaded existing OIDC signing key");

	Ok(key)
}
