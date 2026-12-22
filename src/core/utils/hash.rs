//! Password hashing and cryptographic digest utilities.
//!
//! Password helpers use Argon2id with a fresh random salt for each new hash.
//! Bcrypt is verify-only, for hashes imported from Synapse, as is Argon2 keyed
//! with a secret, for those of Matrix Authentication Service. The SHA-256
//! submodule provides byte-oriented digest helpers.

mod argon;
mod bcrypt;

pub mod sha256;

pub use self::{
	argon::{
		Cost, PhcString, is_keyed_argon2_hash, password, verify_keyed_password, verify_password,
	},
	bcrypt::{can_upgrade_bcrypt_password, is_bcrypt_hash, verify_bcrypt_password},
};
