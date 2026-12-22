use std::{
	net::{IpAddr, Ipv4Addr},
	pin::pin,
	time::Duration,
};

use futures::poll;
use ruma::user_id;
use tokio::time::timeout;
use tuwunel_core::{Result, config::Figment, utils::hash::verify_password};

use crate::{
	integrity::userid_password::classify,
	test_utils::{SYNAPSE_TEMP123, fixture, imported_user, released_after},
	users::{PASSWORD_DISABLED, PASSWORD_SENTINEL},
};

const CLIENT: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

// Synapse-written, as in the `tuwunel_core::utils::hash::bcrypt` tests.
const LIGATURE_PEPPERED: &str = "$2b$04$9SMMk5qKoEt.oHskh3mwQuQ0uI/591axMf.QQekk27E9kLsGFfRGG";
const X80_PEPPERED: &str = "$2b$04$OLl6gVSgULlJ03KbYhRSaeByYYfG0U7sptc9IzSsp5MIJ0SDJrBpO";

// Synapse-written from `*`, the plaintext the password sentinel reserves.
const SENTINEL_HASHED: &str = "$2b$04$ClonEG13mZ0OZdjwTMShYO1ECGwLQUT8RWrSs8Jxcv2zt1FH6VKYC";

// Keyed with "mas secret", as in the `tuwunel_core::utils::hash::argon` tests.
const TEMP123_KEYED: &str = concat!(
	"$argon2id$v=19$m=64,t=1,p=1,keyid=aW1wb3J0ZWQ$c2FsdHNhbHRzYWx0c2FsdA$",
	"q4tnt7PK6IVEaGRuhzFf3PQkgfW3qMlwjHzr1DerNSg",
);

#[tokio::test]
async fn bcrypt_login_upgrades_to_argon2id() -> Result {
	// Not the Argon2id defaults, so the upgrade shows whose cost it used.
	let config = Figment::new()
		.merge(("authentication.argon2.m_cost", 64))
		.merge(("authentication.argon2.t_cost", 1));

	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let users = &fixture.services.users;
	let user_id = user_id!("@imported:localhost");

	imported_user(&fixture.services, user_id, SYNAPSE_TEMP123).await?;

	let wrong = users
		.password_login(user_id, "temp321", CLIENT)
		.await
		.expect_err("wrong password rejected");

	let unknown = users
		.password_login(user_id!("@unknown:localhost"), "temp321", CLIENT)
		.await
		.expect_err("unknown account rejected");

	assert_eq!(
		(wrong.kind(), wrong.status_code(), wrong.message()),
		(unknown.kind(), unknown.status_code(), unknown.message()),
	);

	assert_eq!(users.password_hash(user_id).await?, SYNAPSE_TEMP123);

	let (_, upgraded) = users
		.password_login(user_id, "temp123", CLIENT)
		.await?;

	let cost = fixture.services.config.password_hash_cost();
	let params = format!("$m={},t={},p={}$", cost.m_cost, cost.t_cost, cost.p_cost);

	assert!(upgraded.starts_with("$argon2id$"), "{upgraded}");
	assert!(upgraded.contains(&params), "{upgraded}");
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
	let long = [x80_typo.as_str(), x80.as_str()];
	let unicode = ["\u{fb01}x\u{0301}", "fix\u{0301}"];
	let cases = [
		(user_id!("@unicode:localhost"), LIGATURE_PEPPERED, unicode),
		(user_id!("@long:localhost"), X80_PEPPERED, long),
	];

	for (user_id, imported, passwords) in cases {
		imported_user(&fixture.services, user_id, imported).await?;

		for password in passwords {
			let (_, verified) = users
				.password_login(user_id, password, CLIENT)
				.await?;

			assert_eq!(verified, imported);
			assert_eq!(users.password_hash(user_id).await?, imported);
		}
	}

	Ok(())
}

#[tokio::test]
async fn bcrypt_check_waits_for_a_free_slot() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let users = &fixture.services.users;
	let user_id = user_id!("@queued:localhost");
	let slots = &users.checking_imported_password;
	let every_slot = slots.available_permits().try_into()?;
	let held = slots
		.acquire_many(every_slot)
		.await
		.expect("an open semaphore");

	let mut check =
		pin!(users.verify_and_upgrade_password(user_id, "temp321", SYNAPSE_TEMP123.into()));

	// A check at cost 4 takes a millisecond or so once it runs.
	timeout(Duration::from_millis(500), check.as_mut())
		.await
		.expect_err("no slot was free");

	drop(held);
	check.await.expect_err("wrong password rejected");

	Ok(())
}

#[tokio::test]
async fn bcrypt_check_holds_its_slot_while_it_runs() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let users = &fixture.services.users;
	let user_id = user_id!("@slow:localhost");
	let slots = &users.checking_imported_password;
	let every_slot = slots.available_permits();

	// 512 times the work of the fixture's cost, so the check outlasts the assertion.
	let slow = SYNAPSE_TEMP123.replacen("$04$", "$13$", 1);
	let mut check = pin!(users.verify_and_upgrade_password(user_id, "temp321", slow));

	assert!(poll!(check.as_mut()).is_pending());
	assert!(slots.available_permits() < every_slot, "the running check gave up its slot");
	check.await.expect_err("wrong password rejected");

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
async fn keyed_argon2_login_upgrades_to_unkeyed() -> Result {
	let config = Figment::new().merge(("authentication.imported_argon2_secret", "mas secret"));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let users = &fixture.services.users;
	let user_id = user_id!("@keyed:localhost");

	imported_user(&fixture.services, user_id, TEMP123_KEYED).await?;

	users
		.password_login(user_id, "temp321", CLIENT)
		.await
		.expect_err("wrong password rejected");

	assert_eq!(users.password_hash(user_id).await?, TEMP123_KEYED);

	let (_, upgraded) = users
		.password_login(user_id, "temp123", CLIENT)
		.await?;

	assert_eq!(users.password_hash(user_id).await?, upgraded);

	verify_password("temp123", &upgraded)
}

#[tokio::test]
async fn bcrypt_login_keeps_a_hash_of_the_sentinel() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let users = &fixture.services.users;
	let user_id = user_id!("@starred:localhost");

	imported_user(&fixture.services, user_id, SENTINEL_HASHED).await?;

	let (_, verified) = users
		.password_login(user_id, PASSWORD_SENTINEL, CLIENT)
		.await?;

	let stored = users.password_hash(user_id).await?;

	assert_eq!(verified, SENTINEL_HASHED);
	assert_eq!(stored, SENTINEL_HASHED);
	assert!(classify(user_id.as_bytes(), stored.as_bytes()).is_none());

	Ok(())
}

#[tokio::test]
async fn upgrade_never_overwrites_a_password_written_meanwhile() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let users = &fixture.services.users;
	let cases = [
		(user_id!("@changed:localhost"), Some("new password")),
		(user_id!("@deactivated:localhost"), None),
	];

	for (user_id, password) in cases {
		imported_user(&fixture.services, user_id, SYNAPSE_TEMP123).await?;

		let held = users.changing_password.lock(user_id).await;
		let written_meanwhile = async {
			users
				.set_password_locked(user_id, password)
				.await
				.expect("written under the password lock");
		};

		let upgrade = users.upgrade_imported_hash(user_id, "temp123", SYNAPSE_TEMP123.into());
		let kept = released_after(held, written_meanwhile, upgrade).await;
		let stored = users.password_hash(user_id).await?;

		assert_eq!(kept, SYNAPSE_TEMP123);
		match password {
			| Some(password) => verify_password(password, &stored)?,
			| None => assert_eq!(stored, PASSWORD_DISABLED),
		}
	}

	Ok(())
}
