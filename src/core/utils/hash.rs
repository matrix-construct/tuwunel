//! Password hashing and cryptographic digest utilities.
//!
//! Password helpers use Argon2id with a fresh random salt for each new hash.
//! Bcrypt is verify-only, for hashes imported from Synapse. The SHA-256
//! submodule provides byte-oriented digest helpers.

mod argon;
mod bcrypt;

pub mod sha256;

pub use self::{
	argon::{Cost, PhcString, password, verify_password},
	bcrypt::{is_bcrypt_hash, is_only_bcrypt_match, verify_bcrypt_password},
};
