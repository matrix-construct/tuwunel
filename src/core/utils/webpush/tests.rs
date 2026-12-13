use std::iter::once;

use aws_lc_rs::agreement::{ECDH_P256, PrivateKey};
use ruma::{
	api::error::ErrorKind,
	serde::{Base64, base64::UrlSafe},
};

use super::{
	CEK_INFO, MAX_PLAINTEXT, NONCE_INFO, Receiver, Subscription, WEBPUSH_INFO, hkdf, record,
	shared_secret,
};
use crate::Result;

// RFC 8291 §5 and Appendix A.
const AS_PRIVATE: &str = "yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw";

const AS_PUBLIC: &str = concat!(
	"BP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIg",
	"Dll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A8",
);

const UA_PRIVATE: &str = "q1dXpw3UpT5VOmu_cf_v6ih07Aems3njxI-JWgLcM94";

// Split mid-run, else the typos lint reads a misspelling in the run.
const UA_PUBLIC: &str = concat!(
	"BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcx",
	"aOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkN",
	"toIAiw4",
);

const SALT: &str = "DGv6ra1nlYgDCS1FRnbzlw";

const AUTH: &str = "BTBZMqHH6r4Tts7J_aSIgg";

const PLAINTEXT: &[u8] = b"When I grow up, I want to be a watermelon";

const ECDH_SECRET: &str = "kyrL1jIIOHEzg3sM2ZWRHDRB62YACZhhSlknJ672kSs";

const IKM: &str = "S4lYMb_L0FxCeq0WhDx813KgSYqU26kOyzWUdsXYyrg";

const CEK: &str = "oIhVW04MRdy2XN9CiKLxTg";

const NONCE: &str = "4h_95klXJ5E_qnoN";

const BODY: &str = concat!(
	"DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27ml",
	"mlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A_yl95bQpu6cVPT",
	"pK4Mqgkf1CXztLVBSt2Ks3oZwbuwXPXLWyouBWLVWGNWQexSgSxsj_Qulcy4a-fN",
);

/// RFC 8291's worked example comes out byte for byte.
///
/// The example's sender key and salt are injected, so every intermediate and
/// the body can be compared.
#[test]
fn rfc8291_appendix_a_byte_exact() -> Result {
	let sender = private_key(AS_PRIVATE);
	let subscription = Subscription::parse(UA_PUBLIC, AUTH)?;
	let salt: [u8; 16] = b64(SALT).as_slice().try_into()?;
	let secret = shared_secret(&sender, &b64(UA_PUBLIC))?;
	let info = [WEBPUSH_INFO, &b64(UA_PUBLIC), &b64(AS_PUBLIC)];
	let ikm: [u8; 32] = hkdf(&b64(AUTH), &secret, &info)?;
	let cek: [u8; 16] = hkdf(&salt, &ikm, &[CEK_INFO])?;
	let nonce: [u8; 12] = hkdf(&salt, &ikm, &[NONCE_INFO])?;
	let body = subscription.seal(&sender, &salt, PLAINTEXT)?;

	assert_eq!(secret.as_slice(), b64(ECDH_SECRET), "ecdh_secret");
	assert_eq!(ikm.as_slice(), b64(IKM), "IKM");
	assert_eq!(cek.as_slice(), b64(CEK), "CEK");
	assert_eq!(nonce.as_slice(), b64(NONCE), "NONCE");

	// RFC 8291 §5 says "Content-Length: 145", but its own body decodes to 144.
	assert_eq!(body.len(), 144, "body length");
	assert_eq!(body, b64(BODY), "body");

	Ok(())
}

/// RFC 8188's first example comes out byte for byte.
///
/// It is one record with an empty key id, so it checks the coding apart from
/// Web Push's key agreement.
#[test]
fn rfc8188_section_3_1_byte_exact() -> Result {
	let expected = b64("I1BsxtFttlv3u_Oo94xnmwAAEAAA-NAVub2qFgBEuQKRapoZu-IxkIva3MEB1PD-ly8Thjg");
	let salt = expected[..16].try_into()?;
	let body = record(&b64("yqdlZ-tYemfogSmv7Ws5PQ"), &salt, &[], b"I am the walrus")?;

	// RFC 8188 §3.1 says "54-octet", but its own 71-character body decodes to 53.
	assert_eq!(body.len(), 53, "body length");
	assert_eq!(body, expected, "body");

	Ok(())
}

/// The receiver opens RFC 8291's body with the example's user agent key.
///
/// The tests that decrypt fresh messages rest on this receiver being right.
#[test]
fn receiver_decrypts_the_rfc8291_vector() -> Result {
	let receiver = Receiver {
		private: private_key(UA_PRIVATE),
		public: b64(UA_PUBLIC).as_slice().try_into()?,
		auth: b64(AUTH).as_slice().try_into()?,
	};

	assert_eq!(receiver.decrypt(&b64(BODY))?, PLAINTEXT);

	Ok(())
}

/// Two messages for one subscription differ in salt and key id, and each
/// opens.
///
/// Reusing both the salt and the sender key would repeat the content key and
/// nonce.
#[test]
fn each_message_has_a_fresh_salt_and_key() -> Result {
	let (receiver, subscription) = generated()?;
	let message = br#"{"event_id":"$x","room_id":"!r:example.org","counts":{"unread":2}}"#;
	let first = subscription.encrypt(message)?;
	let second = subscription.encrypt(message)?;

	assert_ne!(first[..16], second[..16], "fresh salt per message");
	assert_ne!(first[21..86], second[21..86], "fresh ephemeral key per message");
	assert_eq!(receiver.decrypt(&first)?, message);
	assert_eq!(receiver.decrypt(&second)?, message);

	Ok(())
}

/// A key or secret of the wrong length, alphabet or encoding is refused as an
/// invalid parameter.
///
/// The hybrid key is a valid point, so only the format check refuses it.
#[test]
fn subscription_parse_refuses_bad_keys() {
	let point = b64(UA_PUBLIC);
	let standard = UA_PUBLIC.replace('-', "+").replace('_', "/");
	let refused = [
		(encode(&point[..64]), AUTH.to_owned(), "64-byte key"),
		(encode(&compressed(&point)), AUTH.to_owned(), "compressed key"),
		(encode(&off_curve(&point)), AUTH.to_owned(), "key off the curve"),
		(encode(&hybrid(&point)), AUTH.to_owned(), "hybrid key"),
		(standard, AUTH.to_owned(), "standard alphabet"),
		(format!("{UA_PUBLIC}="), AUTH.to_owned(), "padded key"),
		(UA_PUBLIC.to_owned(), AUTH.replace("gg", "gh"), "nonzero unused auth bits"),
		(UA_PUBLIC.to_owned(), encode(&[0; 15]), "15-byte auth"),
	];

	for (pushkey, auth, case) in refused {
		let error = Subscription::parse(&pushkey, &auth)
			.err()
			.unwrap_or_else(|| panic!("{case} is refused"));

		assert_eq!(error.kind(), ErrorKind::InvalidParam, "{case}: {error}");
	}
}

/// The plaintext limit fills exactly a 4096-byte body, and one byte more is
/// too large.
///
/// Push services need accept no larger body.
#[test]
fn plaintext_budget_is_exact() -> Result {
	let (_, subscription) = generated()?;
	let largest = subscription.encrypt(&[0; MAX_PLAINTEXT])?;
	let error = subscription
		.encrypt(&[0; MAX_PLAINTEXT + 1])
		.expect_err("one byte over is refused");

	assert_eq!(largest.len(), 4096, "the largest message fills the body");
	assert_eq!(error.kind(), ErrorKind::TooLarge, "{error}");

	Ok(())
}

/// Returns the 33-byte compressed encoding of an uncompressed point.
fn compressed(point: &[u8]) -> Vec<u8> { prefixed(0x02, point, 33) }

/// Returns the hybrid encoding of an uncompressed point.
///
/// AWS-LC parses a hybrid point only when its prefix carries y's parity, so
/// a mismatched prefix would be refused without the format check.
fn hybrid(point: &[u8]) -> Vec<u8> { prefixed(0x06, point, 65) }

/// Returns the first `len` bytes of a point under a new encoding prefix.
///
/// Both the compressed and the hybrid prefix carry y's parity in their low
/// bit, so it is set from the point's last byte.
fn prefixed(prefix: u8, point: &[u8], len: usize) -> Vec<u8> {
	let parity = point[64] & 1;

	once(prefix | parity)
		.chain(point[1..len].iter().copied())
		.collect()
}

/// Returns the point with its last bit flipped, which puts it off the curve.
fn off_curve(point: &[u8]) -> Vec<u8> {
	point[..64]
		.iter()
		.copied()
		.chain(once(point[64] ^ 1))
		.collect()
}

fn generated() -> Result<(Receiver, Subscription)> {
	let receiver = Receiver::generate()?;
	let subscription = Subscription::parse(&receiver.pushkey(), &receiver.auth())?;

	Ok((receiver, subscription))
}

fn private_key(encoded: &str) -> PrivateKey {
	PrivateKey::from_private_key(&ECDH_P256, &b64(encoded))
		.expect("test vector is a P-256 scalar")
}

fn b64(encoded: &str) -> Vec<u8> {
	Base64::<UrlSafe>::parse(encoded)
		.expect("test vector is base64url")
		.into_inner()
}

fn encode(bytes: &[u8]) -> String { Base64::<UrlSafe, _>::new(bytes).encode() }
