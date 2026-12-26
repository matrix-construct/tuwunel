//! Cross-signing keys made as a client makes them.
//!
//! Only a binary declaring it by path compiles it, so the boot fixture's other
//! binaries stay free of its dead code.

use serde_json::{Value, json};
use tuwunel_core::{
	Result, err, implement,
	ruma::{
		UserId,
		serde::{Base64, base64::Standard},
		signatures::{Ed25519KeyPair, KeyPair, to_canonical_json_string_for_signing},
	},
	utils::to_canonical_object,
};

/// A cross-signing key pair.
///
/// The key's ID is its own public key, as the server requires.
pub(crate) struct SigningKey {
	pair: Ed25519KeyPair,
	pub(crate) public_key: String,
}

/// The body uploading three new cross-signing keys of a user.
///
/// The root key signs the other two and carries no signature.
pub(crate) fn signing_keys(user_id: &UserId) -> Result<Value> {
	let root = SigningKey::new()?;
	let signed = |usage| root.sign(user_id, SigningKey::new()?.object(user_id, usage));

	let keys = json!({
		"master_key": root.object(user_id, "master"),
		"self_signing_key": signed("self_signing")?,
		"user_signing_key": signed("user_signing")?,
	});

	Ok(keys)
}

#[implement(SigningKey)]
pub(crate) fn new() -> Result<Self> {
	let pair = Ed25519KeyPair::from_der(&Ed25519KeyPair::generate(), "unused".into())
		.map_err(|e| err!("cross-signing key: {e}"))?;

	let public_key = Base64::<Standard, _>::new(pair.public_key()).encode();

	Ok(Self { pair, public_key })
}

#[implement(SigningKey)]
pub(crate) fn object(&self, user_id: &UserId, usage: &str) -> Value {
	let Self { public_key, .. } = self;

	json!({"user_id": user_id, "usage": [usage],
		"keys": {format!("ed25519:{public_key}"): public_key}})
}

/// Signs the object, replacing all its signatures.
///
/// `signer` is the user this key belongs to.
#[implement(SigningKey)]
pub(crate) fn sign(&self, signer: &UserId, mut object: Value) -> Result<Value> {
	let canonical = to_canonical_json_string_for_signing(&to_canonical_object(&object)?)?;
	let signature = self.pair.sign(canonical.as_bytes()).base64();
	let key_id = format!("ed25519:{}", self.public_key);

	object["signatures"] = json!({signer.as_str(): {key_id: signature}});

	Ok(object)
}
