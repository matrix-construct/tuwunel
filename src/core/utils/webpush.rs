//! Web Push message encryption: RFC 8291 over the `aes128gcm` content coding
//! of RFC 8188.
//!
//! Each message is sealed for one subscription as a single record, under a
//! fresh ephemeral key and salt. [`Receiver`] is the user agent's side, which
//! tests use to open what was sealed.

#[cfg(test)]
mod tests;

use aws_lc_rs::{
	aead::{AES_128_GCM, Aad, LessSafeKey, Nonce, UnboundKey},
	agreement::{
		ECDH_P256, ParsedPublicKey, ParsedPublicKeyFormat, PrivateKey, UnparsedPublicKey, agree,
	},
	error::Unspecified,
	hkdf::{HKDF_SHA256, KeyType, Okm, Salt},
	rand::fill,
};
use ruma::serde::{Base64, base64::UrlSafe};

use crate::{Err, Error, Result, checked, err, implement};

// An uncompressed P-256 point: a subscription's key, and a record's key id.
type Point = [u8; POINT_LEN];

type Auth = [u8; AUTH_LEN];

type RecordSalt = [u8; SALT_LEN];

struct Len<const N: usize>;

/// A push subscription's receiving key and authentication secret.
///
/// Both are validated when parsed, so any plaintext within [`MAX_PLAINTEXT`]
/// can be sealed for a subscription that parsed.
#[derive(Clone, Copy)]
pub struct Subscription {
	public: Point,
	auth: Auth,
}

/// The user agent's side of a subscription, which opens what
/// [`Subscription::encrypt`] sealed for it.
///
/// Production never decrypts; this exists for tests.
#[doc(hidden)]
pub struct Receiver {
	private: PrivateKey,
	public: Point,
	auth: Auth,
}

/// The largest plaintext one message carries (RFC 8291 §4).
///
/// It fills a 4096-byte body: the 86-byte header, then the plaintext, its
/// delimiter and the 16-byte tag.
pub const MAX_PLAINTEXT: usize = 3993;

// RFC 8291 §4: the record size every message declares.
const RECORD_SIZE: u32 = 4096;

// RFC 8188 §2: the padding delimiter of a final record.
const DELIMITER: u8 = 0x02;

const POINT_LEN: usize = 65;

const AUTH_LEN: usize = 16;

const SALT_LEN: usize = 16;

const TAG_LEN: usize = 16;

const WEBPUSH_INFO: &[u8] = b"WebPush: info\0";

const CEK_INFO: &[u8] = b"Content-Encoding: aes128gcm\0";

const NONCE_INFO: &[u8] = b"Content-Encoding: nonce\0";

/// Decodes a subscription from its pushkey and `auth` secret, both base64url.
///
/// MSC4174 requires canonical unpadded base64url for both fields.
///
/// # Errors
///
/// `M_INVALID_PARAM` when either encoding or decoded length is invalid, or the key
/// is not an uncompressed point on P-256.
#[implement(Subscription)]
pub fn parse(pushkey: &str, auth: &str) -> Result<Self> {
	let public: Point = decode(pushkey, "pushkey")?;
	let auth = decode(auth, "auth secret")?;
	let format = ParsedPublicKey::try_from(&UnparsedPublicKey::new(&ECDH_P256, &public))
		.map_err(|_| err!(Request(InvalidParam("Web Push pushkey is not a P-256 point."))))?
		.format();

	if format != ParsedPublicKeyFormat::Uncompressed {
		return Err!(Request(InvalidParam("Web Push pushkey is not an uncompressed point.")));
	}

	Ok(Self { public, auth })
}

/// Seals one message for this subscription.
///
/// Every call takes a fresh ephemeral key and salt, so no two messages share
/// a content key or nonce.
///
/// # Errors
///
/// `M_TOO_LARGE` over [`MAX_PLAINTEXT`] bytes. Any other error is a failure of
/// the system's randomness or of the cryptographic library.
#[implement(Subscription)]
pub fn encrypt(&self, plaintext: &[u8]) -> Result<Vec<u8>> {
	if plaintext.len() > MAX_PLAINTEXT {
		return Err!(Request(TooLarge("Web Push message exceeds {MAX_PLAINTEXT} bytes.")));
	}

	let sender = private_key()?;

	self.seal(&sender, &random()?, plaintext)
}

/// Seals under a given ephemeral key and salt (RFC 8291 §3.4).
///
/// The RFC's worked example injects both here.
#[implement(Subscription)]
fn seal(&self, sender: &PrivateKey, salt: &RecordSalt, plaintext: &[u8]) -> Result<Vec<u8>> {
	let keyid = public_point(sender)?;
	let ikm = ikm(sender, &self.public, &self.auth, &self.public, &keyid)?;

	record(&ikm, salt, &keyid, plaintext)
}

/// A new subscription: a fresh P-256 key and authentication secret.
///
/// A test registers its pushkey and secret as a browser would.
///
/// # Errors
///
/// A failure of the system's randomness or of the cryptographic library.
#[implement(Receiver)]
pub fn generate() -> Result<Self> {
	let private = private_key()?;
	let public = public_point(&private)?;

	Ok(Self { private, public, auth: random()? })
}

/// The key a client registers as its pushkey, base64url without padding.
///
/// It is public: the server encrypts to it.
#[implement(Receiver)]
#[inline]
#[must_use]
pub fn pushkey(&self) -> String { Base64::<UrlSafe, _>::new(self.public).encode() }

/// The authentication secret a client registers, base64url without padding.
///
/// It is shared with the server alone and binds each message's keys to it.
#[implement(Receiver)]
#[inline]
#[must_use]
pub fn auth(&self) -> String { Base64::<UrlSafe, _>::new(self.auth).encode() }

/// Opens one message sealed for this subscription.
///
/// It checks the declared record size, derives the keys from the body's key
/// id, and strips the delimiter.
///
/// # Errors
///
/// When the header is truncated or declares another record size, the record
/// does not authenticate under this subscription, or its plaintext does not
/// end in the final delimiter.
#[implement(Receiver)]
pub fn decrypt(&self, body: &[u8]) -> Result<Vec<u8>> {
	let malformed = || err!("Web Push body is not one aes128gcm record.");
	let (salt, rest) = body.split_first_chunk().ok_or_else(malformed)?;
	let (rs, rest) = rest.split_first_chunk().ok_or_else(malformed)?;
	let (idlen, rest) = rest.split_first().ok_or_else(malformed)?;
	let (keyid, ciphertext) = rest
		.split_at_checked(usize::from(*idlen))
		.ok_or_else(malformed)?;

	if u32::from_be_bytes(*rs) != RECORD_SIZE {
		return Err!("Web Push record size is not {RECORD_SIZE}.");
	}

	let ikm = ikm(&self.private, keyid, &self.auth, &self.public, keyid)?;
	let content = open(&ikm, salt, ciphertext)?;

	without_delimiter(content).ok_or_else(malformed)
}

impl<const N: usize> KeyType for Len<N> {
	#[inline]
	fn len(&self) -> usize { N }
}

fn private_key() -> Result<PrivateKey> { PrivateKey::generate(&ECDH_P256).map_err(unspecified) }

fn decode<const N: usize>(encoded: &str, field: &str) -> Result<[u8; N]> {
	let decoded = Base64::<UrlSafe, [u8; N]>::parse(encoded)
		.map_err(|e| err!(Request(InvalidParam("Web Push {field} is invalid: {e}"))))?;

	if decoded.encode() != encoded {
		return Err!(Request(InvalidParam("Web Push {field} is not canonical base64url.")));
	}

	Ok(decoded.into_inner())
}

fn random<const N: usize>() -> Result<[u8; N]> {
	let mut bytes = [0; N]; // rand::fill out-param

	fill(&mut bytes)
		.map(|()| bytes)
		.map_err(unspecified)
}

fn public_point(private: &PrivateKey) -> Result<Point> {
	private
		.compute_public_key()
		.map_err(unspecified)?
		.as_ref()
		.try_into()
		.map_err(|_| err!("P-256 public key is not {POINT_LEN} bytes."))
}

/// The input keying material of one message (RFC 8291 §3.3).
///
/// Either side agrees with the other's key; the info names the user agent's
/// key first, then the sender's.
fn ikm(
	private: &PrivateKey,
	peer: &[u8],
	auth: &Auth,
	ua_public: &Point,
	as_public: &[u8],
) -> Result<[u8; 32]> {
	let secret = shared_secret(private, peer)?;

	hkdf(auth, &secret, &[WEBPUSH_INFO, ua_public, as_public])
}

fn shared_secret(private: &PrivateKey, peer: &[u8]) -> Result<[u8; 32]> {
	let peer = UnparsedPublicKey::new(&ECDH_P256, peer);

	agree(private, peer, Unspecified, |secret| secret.try_into().map_err(|_| Unspecified))
		.map_err(unspecified)
}

fn hkdf<const N: usize>(salt: &[u8], ikm: &[u8], info: &[&[u8]]) -> Result<[u8; N]> {
	Salt::new(HKDF_SHA256, salt)
		.extract(ikm)
		.expand(info, Len)
		.and_then(expanded)
		.map_err(unspecified)
}

fn expanded<const N: usize>(okm: Okm<'_, Len<N>>) -> Result<[u8; N], Unspecified> {
	let mut out = [0; N]; // Okm::fill out-param

	okm.fill(&mut out).map(|()| out)
}

// RFC 8188 §2: one record, the header then the sealed plaintext and delimiter.
fn record(ikm: &[u8], salt: &RecordSalt, keyid: &[u8], plaintext: &[u8]) -> Result<Vec<u8>> {
	let idlen = u8::try_from(keyid.len())?;
	let rs = RECORD_SIZE.to_be_bytes();
	let header: [&[u8]; 4] = [salt, &rs, &[idlen], keyid];

	seal_record(&cipher(ikm, salt)?, nonce(ikm, salt)?, &header, plaintext)
}

fn cipher(ikm: &[u8], salt: &RecordSalt) -> Result<LessSafeKey> {
	let cek: [u8; 16] = hkdf(salt, ikm, &[CEK_INFO])?;

	UnboundKey::new(&AES_128_GCM, &cek)
		.map(LessSafeKey::new)
		.map_err(unspecified)
}

fn nonce(ikm: &[u8], salt: &RecordSalt) -> Result<Nonce> {
	hkdf(salt, ikm, &[NONCE_INFO]).map(Nonce::assume_unique_for_key)
}

fn seal_record(
	key: &LessSafeKey,
	nonce: Nonce,
	header: &[&[u8]],
	plaintext: &[u8],
) -> Result<Vec<u8>> {
	let header_len: usize = header.iter().copied().map(<[u8]>::len).sum();
	let plaintext_len = plaintext.len();
	let capacity = checked!(header_len + plaintext_len + 1 + TAG_LEN)?;
	let bytes = header
		.iter()
		.copied()
		.flatten()
		.chain(plaintext)
		.chain([&DELIMITER]);

	seal_in_place(key, nonce, Vec::with_capacity(capacity), header_len, bytes)
}

/// Fills `body`, then seals everything past the header and appends the tag.
///
/// The buffer is sized by the caller, so it never reallocates.
fn seal_in_place<'a, Bytes>(
	key: &LessSafeKey,
	nonce: Nonce,
	mut body: Vec<u8>,
	header_len: usize,
	bytes: Bytes,
) -> Result<Vec<u8>>
where
	Bytes: Iterator<Item = &'a u8>,
{
	body.extend(bytes);

	let tag = key
		.seal_in_place_separate_tag(nonce, Aad::empty(), &mut body[header_len..])
		.map_err(unspecified)?;

	body.extend_from_slice(tag.as_ref());

	Ok(body)
}

fn open(ikm: &[u8], salt: &RecordSalt, ciphertext: &[u8]) -> Result<Vec<u8>> {
	open_in_place(&cipher(ikm, salt)?, nonce(ikm, salt)?, ciphertext.to_vec())
}

fn open_in_place(key: &LessSafeKey, nonce: Nonce, mut content: Vec<u8>) -> Result<Vec<u8>> {
	let len = key
		.open_in_place(nonce, Aad::empty(), &mut content)
		.map_err(|_| err!("Web Push body does not open under this subscription."))?
		.len();

	content.truncate(len);

	Ok(content)
}

/// The plaintext of a final record.
///
/// This coding adds no padding, so the delimiter must be the last byte;
/// `None` when it is not.
fn without_delimiter(mut content: Vec<u8>) -> Option<Vec<u8>> {
	content
		.pop()
		.filter(|&last| last == DELIMITER)
		.map(|_| content)
}

// An aws-lc failure on input that already passed validation: a defect.
fn unspecified(_: Unspecified) -> Error { err!("Web Push encryption failed.") }
