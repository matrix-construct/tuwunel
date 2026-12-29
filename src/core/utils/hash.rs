//! Password hashing and cryptographic digest utilities.
//!
//! Password helpers use Argon2id with a fresh random salt for each new hash.
//! Bcrypt hashes imported from Synapse, and Argon2 hashes keyed with a secret
//! imported from Matrix Authentication Service, are only verified. The SHA-256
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
