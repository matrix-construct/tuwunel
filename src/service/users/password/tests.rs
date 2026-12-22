use std::net::{IpAddr, Ipv4Addr};

use ruma::{UserId, user_id};
use tuwunel_core::{Result, config::Figment};

use crate::{Services, test_utils::fixture};

const CLIENT: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

// Synapse-written fixtures; see `tuwunel_core::utils::hash::bcrypt` tests.
const TEMP123: &str = "$2b$04$i5HtYTXiQ1Z84wjDcUZ8desol8lW.3WfqH6/m7wM5wkGR1ABftZAy";
const LIGATURE_PEPPERED: &str = "$2b$04$9SMMk5qKoEt.oHskh3mwQuQ0uI/591axMf.QQekk27E9kLsGFfRGG";
const X80_PEPPERED: &str = "$2b$04$OLl6gVSgULlJ03KbYhRSaeByYYfG0U7sptc9IzSsp5MIJ0SDJrBpO";

async fn imported_user(services: &Services, user_id: &UserId, hash: &str) -> Result {
	services
		.users
		.create(user_id, Some("placeholder"), None)
		.await?;

	services.db["userid_password"].insert(user_id, hash);

	Ok(())
}

#[tokio::test]
async fn bcrypt_login_upgrades_to_argon2id() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let users = &fixture.services.users;
	let user_id = user_id!("@imported:localhost");
	imported_user(&fixture.services, user_id, TEMP123).await?;

	users
		.password_login(user_id, "temp321", CLIENT)
		.await
		.expect_err("wrong password rejected");
	assert_eq!(users.password_hash(user_id).await?, TEMP123);

	let (_, upgraded) = users
		.password_login(user_id, "temp123", CLIENT)
		.await?;
	assert!(upgraded.starts_with("$argon2id$"), "{upgraded}");
	assert_eq!(users.password_hash(user_id).await?, upgraded);

	let (_, unchanged) = users
		.password_login(user_id, "temp123", CLIENT)
		.await?;
	assert_eq!(unchanged, upgraded);

	Ok(())
}

#[tokio::test]
async fn bcrypt_hash_other_passwords_match_is_kept() -> Result {
	let config = Figment::new().merge(("authentication.imported_bcrypt_pepper", "pepper"));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let users = &fixture.services.users;
	let x80 = "x".repeat(80);
	let x80_typo = format!("{}y", "x".repeat(79));
	let cases = [
		(user_id!("@unicode:localhost"), LIGATURE_PEPPERED, [
			"\u{fb01}x\u{0301}",
			"fix\u{0301}",
		]),
		(user_id!("@long:localhost"), X80_PEPPERED, [x80_typo.as_str(), x80.as_str()]),
	];

	for (user_id, imported, passwords) in cases {
		imported_user(&fixture.services, user_id, imported).await?;

		for password in passwords {
			let (_, hash) = users
				.password_login(user_id, password, CLIENT)
				.await?;

			assert_eq!(hash, imported);
			assert_eq!(users.password_hash(user_id).await?, imported);
		}
	}

	Ok(())
}

#[tokio::test]
async fn bcrypt_login_uses_the_configured_pepper() -> Result {
	let config = Figment::new().merge(("authentication.imported_bcrypt_pepper", "pepper"));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let user_id = user_id!("@peppered:localhost");
	imported_user(&fixture.services, user_id, LIGATURE_PEPPERED).await?;

	fixture
		.services
		.users
		.password_login(user_id, "\u{fb01}x\u{0301}", CLIENT)
		.await?;

	Ok(())
}

#[tokio::test]
async fn upgrade_never_overwrites_a_newer_password() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let users = &fixture.services.users;
	let user_id = user_id!("@changed:localhost");
	imported_user(&fixture.services, user_id, TEMP123).await?;

	users
		.set_password(user_id, Some("new password"))
		.await?;
	let changed = users.password_hash(user_id).await?;

	users
		.verify_and_upgrade_password(user_id, "temp123", TEMP123)
		.await?;
	assert_eq!(users.password_hash(user_id).await?, changed);

	Ok(())
}
