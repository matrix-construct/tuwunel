//! The server's VAPID key (RFC 8292) and the tokens it signs.
//!
//! The key is the 32-byte P-256 scalar stored raw under `vapid_secret_key` in
//! the `global` column.

use std::fmt::Write;

use aws_lc_rs::{
	agreement::{ECDH_P256, PrivateKey},
	encoding::{AsBigEndian, EcPrivateKeyBin},
	signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair},
};
use base64::{display::Base64Display, engine::general_purpose::URL_SAFE_NO_PAD as b64};
use http::HeaderValue;
use ruma::{ServerName, api::client::discovery::discover_support::ContactRole};
use serde::Serialize;
use tuwunel_core::{
	Err, Result,
	arrayvec::ArrayString,
	config::WellKnownConfig,
	err, error, implement, info,
	jwt::{Algorithm, EncodingKey, Header, encode},
	utils::time::now_secs,
};
use tuwunel_database::{Database, Map, deserialize_from_slice};
use url::Url;

use super::super::Service;

/// The 65-byte uncompressed P-256 point in base64url without padding.
type PublicKey = ArrayString<PUBLIC_LEN>;

/// The server's VAPID signing key and its public point.
///
/// Both are derived once at load, so signing a token costs no key parsing.
pub(in super::super) struct Vapid {
	key: EncodingKey,
	public: PublicKey,
}

/// A stored token: when to sign anew, the public key and subject it was
/// signed with, and its `Authorization` header.
pub(super) type Token<'a> = (u64, &'a str, &'a str, &'a str);

/// The claims of one VAPID token (RFC 8292 §2).
#[derive(Serialize)]
struct Claims<'a> {
	aud: &'a str,
	exp: u64,
	sub: &'a str,
}

/// The `global` key holding the VAPID private scalar.
pub(super) const KEY: &[u8] = b"vapid_secret_key";

/// How long a token is valid; RFC 8292 §2 caps it at 24 hours.
pub(super) const LIFETIME: u64 = 12 * 60 * 60;

/// How long before its expiry a token is signed anew.
///
/// A token handed out at the last moment could expire in flight or under a
/// push service's clock skew.
pub(super) const MARGIN: u64 = 60;

/// The length of [`PublicKey`]: 65 bytes in unpadded base64.
const PUBLIC_LEN: usize = 87;

/// Loads the server's VAPID key, generating and storing one when there is
/// none.
///
/// A stored key that is not a P-256 scalar turns Web Push off and is kept as
/// it is: a new key would invalidate every subscription at the push services
/// (RFC 8292 §4.2), so only an operator restoring the old key brings it back.
///
/// # Errors
///
/// A database read fails for a reason other than the key's absence, or a new
/// key cannot be generated.
#[implement(Vapid)]
pub(in super::super) fn load(db: &Database) -> Result<Option<Self>> {
	let global = &db["global"];

	Self::adopt(global, global.get_blocking(KEY))
}

/// Adopts the key `read` from `global`, or generates one when it is absent.
///
/// Only the database's absent-key error generates: an I/O fault, even one
/// reporting a file not found, propagates, so a storage failure never
/// replaces the key.
#[implement(Vapid)]
pub(super) fn adopt<Scalar>(global: &Map, read: Result<Scalar>) -> Result<Option<Self>>
where
	Scalar: AsRef<[u8]>,
{
	match read {
		| Err(error) if error.is_missing() => Self::generate(global).map(Some),
		| Err(error) => Err(error),
		| Ok(scalar) => Ok(Self::from_scalar(scalar.as_ref())
			.inspect_err(|error| {
				error!(
					len = scalar.as_ref().len(),
					%error,
					"The stored VAPID key is unusable; Web Push is off until it is restored"
				);
			})
			.ok()),
	}
}

/// Generates a key and stores it once it has proved usable.
///
/// A key that cannot be used is never written, so a failed generation leaves
/// the next boot to try again.
#[implement(Vapid)]
fn generate(global: &Map) -> Result<Self> {
	let scalar: EcPrivateKeyBin<'_> = PrivateKey::generate(&ECDH_P256)
		.and_then(|key| key.as_be_bytes())
		.map_err(|_| err!(error!("Failed to generate a VAPID key")))?;

	let vapid = Self::from_scalar(scalar.as_ref())?;

	global.insert(KEY, scalar.as_ref());
	info!("Generated the VAPID key for Web Push");

	Ok(vapid)
}

/// Builds the signing key and the public point from a private scalar.
///
/// The scalar is checked as a P-256 key on both the key agreement and the
/// signing side before either is kept.
#[implement(Vapid)]
fn from_scalar(scalar: &[u8]) -> Result<Self> {
	let point = PrivateKey::from_private_key(&ECDH_P256, scalar)
		.map_err(|e| err!("not a P-256 private key: {e}"))?
		.compute_public_key()
		.map_err(|_| err!("no public key for the private key"))?;

	let der = EcdsaKeyPair::from_private_key_and_public_key(
		&ECDSA_P256_SHA256_FIXED_SIGNING,
		scalar,
		point.as_ref(),
	)
	.map_err(|e| err!("not a P-256 signing key: {e}"))?
	.to_pkcs8v1()
	.map_err(|_| err!("no PKCS#8 encoding for the signing key"))?;

	Ok(Self {
		key: EncodingKey::from_ec_der(der.as_ref()),
		public: encoded(point.as_ref())?,
	})
}

fn encoded(point: &[u8]) -> Result<PublicKey> {
	let mut public = PublicKey::new(); // fmt::Write target
	write!(public, "{}", Base64Display::new(point, &b64))?;
	Ok(public)
}

/// The server's VAPID public key, base64url without padding, or `None` while
/// Web Push is off.
///
/// Web Push is off when the stored key is not a P-256 scalar; the key is kept
/// for the operator to restore, and nothing advertises or delivers Web Push
/// until then.
#[implement(Service)]
#[inline]
#[must_use]
pub fn vapid_public_key(&self) -> Option<&str> {
	self.vapid
		.as_ref()
		.map(|vapid| vapid.public.as_str())
}

/// The `Authorization` header for one Web Push request to `url` (RFC 8292
/// §3).
///
/// A token is signed per push service origin and reused until a minute
/// before it expires.
///
/// # Errors
///
/// Web Push is off, `url` has no origin to sign for, or signing fails.
#[implement(Service)]
pub async fn vapid_authorization(&self, url: &Url) -> Result<HeaderValue> {
	self.vapid_authorization_at(url, now_secs()).await
}

/// [`Service::vapid_authorization`] at the time `now`, in seconds.
///
/// A stored token is reused only while fresh and signed with the current key
/// and subject, since either can change while the token lives. Concurrent
/// misses both sign, and the last write wins.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
pub(super) async fn vapid_authorization_at(&self, url: &Url, now: u64) -> Result<HeaderValue> {
	let Some(vapid) = self.vapid.as_ref() else {
		return Err!("Web Push is off: the server has no usable VAPID key");
	};

	let origin = url.origin();

	if !origin.is_tuple() {
		return Err!(Request(InvalidParam("The Web Push URL has no origin")));
	}

	let audience = origin.unicode_serialization(); // RFC 8292 §2
	let subject = subject(&self.services.config.well_known, self.services.globals.server_name());

	if let Some(header) = self
		.stored_token(&audience, now, &vapid.public, &subject)
		.await
	{
		return Ok(header);
	}

	let expires = now.saturating_add(LIFETIME);
	let header = vapid.sign(&audience, expires, &subject)?;

	if !self.db.db.is_read_only() {
		let token: Token<'_> = (expires.saturating_sub(MARGIN), &vapid.public, &subject, &header);

		self.db
			.origin_vapidtoken
			.raw_put(&audience, token);
	}

	Ok(HeaderValue::try_from(header)?)
}

/// The stored token for `audience` if it is fresh at `now` and was signed with
/// `public` and `subject`.
///
/// An unreadable row reads as no token, so the caller signs anew.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn stored_token(
	&self,
	audience: &str,
	now: u64,
	public: &str,
	subject: &str,
) -> Option<HeaderValue> {
	let row = self
		.db
		.origin_vapidtoken
		.get(audience)
		.await
		.ok()?;

	let (refresh_at, key, sub, header): Token<'_> = deserialize_from_slice(&row).ok()?;

	let fresh = refresh_at > now && key == public && sub == subject;

	fresh
		.then_some(header)
		.and_then(|header| HeaderValue::from_str(header).ok())
}

#[implement(Vapid)]
fn sign(&self, aud: &str, exp: u64, sub: &str) -> Result<String> {
	let claims = Claims { aud, exp, sub };
	let token = encode(&Header::new(Algorithm::ES256), &claims, &self.key)
		.map_err(|e| err!(error!(error = %e, "Failed to sign a VAPID token")))?;

	Ok(format!("vapid t={token}, k={}", self.public))
}

/// The contact a push service can reach the server's operator at, the
/// token's `sub` claim.
///
/// The first admin support contact with an email address gives a `mailto:`
/// URI; failing that, the client well-known base URL's origin, then the
/// server name over `https`.
pub(super) fn subject(well_known: &WellKnownConfig, server_name: &ServerName) -> String {
	well_known
		.get_contacts()
		.into_iter()
		.filter(|contact| contact.role == ContactRole::Admin)
		.find_map(|contact| {
			contact
				.email_address
				.filter(|address| !address.is_empty())
		})
		.map(|address| format!("mailto:{address}"))
		.or_else(|| {
			well_known
				.client
				.as_ref()
				.map(|client| client.origin().ascii_serialization())
		})
		.unwrap_or_else(|| format!("https://{server_name}"))
}
