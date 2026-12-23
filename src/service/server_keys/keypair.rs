//! Local Ed25519 keypair persistence and initialization.
//!
//! A missing database entry is generated and stored. A stored entry that does
//! not decode is kept as it is and fails the start: a new keypair would change
//! the server's signing identity.

use std::sync::Arc;

use ruma::{api::federation::discovery::VerifyKey, serde::Base64, signatures::Ed25519KeyPair};
use tuwunel_core::{
	Result, debug, debug_info, err, utils,
	utils::{result::NotFound, string_from_bytes},
};
use tuwunel_database::Database;

use super::VerifyKeys;

/// The `global` key holding the local keypair.
///
/// Its value is the keypair's version, `0xFF`, then its DER.
pub(super) const KEY: &[u8] = b"keypair";

/// Initializes the local keypair and its active verify-key map.
///
/// A missing keypair is generated immediately. A stored keypair that cannot be
/// read or decoded is left in place and fails the call, so the server does not
/// start until the keypair loads again or is deliberately removed.
pub(super) fn init(db: &Arc<Database>) -> Result<(Box<Ed25519KeyPair>, VerifyKeys)> {
	let keypair = load(db)?;

	let verify_key = VerifyKey {
		key: Base64::new(keypair.public_key().to_vec()),
	};

	let id = format!("ed25519:{}", keypair.version());
	let verify_keys: VerifyKeys = [(id.try_into()?, verify_key)].into();

	Ok((keypair, verify_keys))
}

fn load(db: &Arc<Database>) -> Result<Box<Ed25519KeyPair>> {
	let (version, key) = db["global"]
		.get_blocking(KEY)
		.present()?
		.map(|ref val| {
			// database deserializer is having trouble with this so it's manual for now
			let mut elems = val.split(|&b| b == b'\xFF');
			let vlen = elems.next().expect("invalid keypair entry").len();
			let ver = string_from_bytes(&val[..vlen]).expect("invalid keypair version");
			let der = val[vlen.saturating_add(1)..].to_vec();
			debug!("Found existing Ed25519 keypair: {ver:?}");
			(ver, der)
		})
		.map_or_else(|| create(db), Ok)?;

	let key = Ed25519KeyPair::from_der(&key, version).map_err(|e| {
		err!(Database(
			"The server signing keypair stored in the database does not decode ({e}). It was \
			 left in place and the server will not start with it, since a new keypair would \
			 change this server's signing identity. Run a build that decodes it, or restore the \
			 database from a backup."
		))
	})?;

	Ok(Box::new(key))
}

fn create(db: &Arc<Database>) -> Result<(String, Vec<u8>)> {
	let keypair = Ed25519KeyPair::generate();

	let id = utils::rand::string(8);
	debug_info!("Generated new Ed25519 keypair: {id:?}");

	let value: (String, Vec<u8>) = (id, keypair.to_vec());

	db["global"].raw_put(KEY, &value);

	Ok(value)
}
