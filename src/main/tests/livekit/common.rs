//! The LiveKit boot tests share a key pair, a call slot and MSC4195's
//! derivations.
//!
//! The derivations are computed here, apart from the server's own code, so a
//! server deriving the wrong room or identity fails the tests.

use std::net::TcpListener;

use base64::{Engine as _, engine::general_purpose::STANDARD_NO_PAD};
use reqwest::Response;
use serde_json::Value;
use tuwunel_core::{
	Result, err,
	jwt::{Algorithm, DecodingKey, Validation, decode},
	utils::hash::sha256::hash as sha256,
};

use super::{client::field, plain_stub::loopback};

pub(crate) const API_KEY: &str = "livekit-boot-key";
pub(crate) const SECRET: &str = "livekit-boot-secret";

// Element Call's spelling of the call slot, which shares a room with MSC4196's.
pub(crate) const SLOT: &str = "m.call#ROOM";
pub(crate) const FOLDED_SLOT: &str = "m.call#room";

/// Binds a stand-in's listener, returned with its `ws://` URL.
///
/// The server takes a LiveKit URL in that scheme and reaches the same listener
/// over plain HTTP.
pub(crate) fn ws_loopback() -> Result<(TcpListener, String)> {
	let (listener, _) = loopback()?;
	let url = format!("ws://{}", listener.local_addr()?);

	Ok((listener, url))
}

pub(crate) fn claims(jwt: &str) -> Result<Value> {
	DecodingKey::from_secret(SECRET.as_bytes())
		.and_then(|key| decode(jwt, &key, &Validation::new(Algorithm::HS256)))
		.map(|token| token.claims)
		.map_err(|e| err!("the token does not verify with the API secret: {e}"))
}

// MSC4195's derivation: unpadded base64 of SHA-256 over a two-string JSON array.
pub(crate) fn derive(first: &str, second: &str) -> String {
	let json = serde_json::to_vec(&[first, second]).expect("two strings serialize");

	STANDARD_NO_PAD.encode(sha256(json))
}

#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn refusal(response: Response) -> Result<(u16, String)> {
	let status = response.status().as_u16();
	let body: Value = response.json().await?;
	let errcode = field(&body, "errcode")?.to_owned();

	Ok((status, errcode))
}

pub(crate) fn with(request: &Value, key: &str, value: impl Into<Value>) -> Value {
	let mut changed = request.clone();

	changed[key] = value.into();
	changed
}
