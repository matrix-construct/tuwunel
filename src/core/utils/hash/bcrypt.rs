use arrayvec::ArrayVec;
use bcrypt::verify;
use icu_normalizer::ComposingNormalizerBorrowed;

use crate::{Result, err, utils::BoolExt};

type Input = ArrayVec<u8, MAX_INPUT_LEN>;

// Synapse defaults to 12; each step doubles the time a check holds a worker.
const MAX_COST: u8 = 16;

// Bcrypt reads no more of the peppered password than this.
const MAX_INPUT_LEN: usize = 72;

/// Whether a stored password hash is bcrypt, as Synapse writes them, at a cost
/// of at most 16.
///
/// `$2x$` is refused: it marks hashes made with crypt_blowfish's sign-extension
/// bug, which the `bcrypt` crate doesn't reproduce.
#[must_use]
pub fn is_bcrypt_hash(hash: &str) -> bool {
	hash.len() == 60
		&& ["$2a$", "$2b$", "$2y$"]
			.iter()
			.any(|prefix| hash.starts_with(prefix))
		&& hash
			.get(4..6)
			.filter(|cost| cost.bytes().all(|byte| byte.is_ascii_digit()))
			.and_then(|cost| cost.parse().ok())
			.is_some_and(|cost: u8| cost <= MAX_COST)
}

/// Verifies a plaintext password against a bcrypt hash written by Synapse.
///
/// Synapse NFKC-normalizes the password and appends its configured pepper
/// before hashing, and bcrypt reads only the first 72 bytes of the result.
/// Malformed hashes and password mismatches return an error.
pub fn verify_bcrypt_password(password: &str, pepper: &str, hash: &str) -> Result {
	let normalized = ComposingNormalizerBorrowed::new_nfkc().normalize(password);
	let input: Input = normalized
		.bytes()
		.chain(pepper.bytes())
		.take(MAX_INPUT_LEN)
		.collect();

	verify(input, hash)
		.map_err(|e| err!("{e}"))?
		.into_option()
		.ok_or_else(|| err!("Password does not match the bcrypt hash."))
}

/// Whether an Argon2id hash of this password may replace the bcrypt hash it
/// matched.
///
/// Normalization and the 72-byte limit let several passwords match one bcrypt
/// hash, and an Argon2id hash of one would refuse the others, among which may
/// be the one the user chose. An ASCII password under the limit shares its hash
/// only with compatibility forms of itself, such as fullwidth letters.
#[must_use]
pub fn can_upgrade_bcrypt_password(password: &str, pepper: &str) -> bool {
	password.is_ascii() && password.len().saturating_add(pepper.len()) < MAX_INPUT_LEN
}

#[cfg(test)]
mod tests {
	use super::{can_upgrade_bcrypt_password, is_bcrypt_hash, verify_bcrypt_password};

	// Fixtures from Python bcrypt 3.2 running Synapse's `_do_hash` at cost 4.
	const TEMP123: &str = "$2b$04$i5HtYTXiQ1Z84wjDcUZ8desol8lW.3WfqH6/m7wM5wkGR1ABftZAy";
	const LIGATURE_PEPPERED: &str =
		"$2b$04$9SMMk5qKoEt.oHskh3mwQuQ0uI/591axMf.QQekk27E9kLsGFfRGG";

	const X80_PEPPERED: &str = "$2b$04$OLl6gVSgULlJ03KbYhRSaeByYYfG0U7sptc9IzSsp5MIJ0SDJrBpO";

	#[test]
	fn recognizes_bcrypt_and_not_argon2() {
		assert!(is_bcrypt_hash(TEMP123));
		assert!(!is_bcrypt_hash("$argon2id$v=19$m=64,t=1,p=1$c2FsdA$aGFzaA"));
		assert!(!is_bcrypt_hash(TEMP123.get(..59).expect("an ASCII hash")));
		assert!(!is_bcrypt_hash(""));
	}

	#[test]
	fn refuses_2x_and_excessive_cost() {
		assert!(is_bcrypt_hash(&TEMP123.replacen("$2b$", "$2y$", 1)));
		assert!(!is_bcrypt_hash(&TEMP123.replacen("$2b$", "$2x$", 1)));
		assert!(is_bcrypt_hash(&TEMP123.replacen("$04$", "$16$", 1)));
		assert!(!is_bcrypt_hash(&TEMP123.replacen("$04$", "$17$", 1)));
		assert!(!is_bcrypt_hash(&TEMP123.replacen("$04$", "$ab$", 1)));
		assert!(!is_bcrypt_hash(&TEMP123.replacen("$04$", "$+4$", 1)));
	}

	#[test]
	fn verifies_a_synapse_hash() {
		verify_bcrypt_password("temp123", "", TEMP123).expect("verified");
		verify_bcrypt_password("temp321", "", TEMP123).expect_err("unverified");
	}

	#[test]
	fn applies_nfkc_and_pepper_like_synapse() {
		verify_bcrypt_password("\u{fb01}x\u{0301}", "pepper", LIGATURE_PEPPERED)
			.expect("verified");

		verify_bcrypt_password("fix\u{0301}", "pepper", LIGATURE_PEPPERED)
			.expect("NFKC-equivalent verified");

		verify_bcrypt_password("\u{fb01}x\u{0301}", "", LIGATURE_PEPPERED)
			.expect_err("missing pepper rejected");
	}

	#[test]
	fn upgrades_only_short_ascii_passwords() {
		let x66 = "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx";
		let (_, x65) = x66.split_at(1);

		assert!(can_upgrade_bcrypt_password("temp123", "pepper"));
		assert!(can_upgrade_bcrypt_password(x65, "pepper"));
		assert!(!can_upgrade_bcrypt_password(x66, "pepper"));
		assert!(!can_upgrade_bcrypt_password("\u{e9}", ""));
	}

	#[test]
	fn ignores_bytes_past_72_like_synapse() {
		let x72 = "x".repeat(72);

		verify_bcrypt_password(&"x".repeat(80), "pepper", X80_PEPPERED).expect("verified");
		verify_bcrypt_password(&x72, "", X80_PEPPERED).expect("truncated input verified");
		verify_bcrypt_password(&"x".repeat(71), "", X80_PEPPERED).expect_err("short rejected");
	}
}
