//! Account data a foreign database keeps in columns of its own.
//!
//! No service-level test can create a foreign column, so a native column stands
//! in for each, walked by the check and handed to the repair directly. The
//! ladder opens the real column by name, so on this database it finds none and
//! finishes each step at once.

use std::sync::Arc;

use futures::StreamExt;
use ruma::{DeviceId, UserId, device_id, profile::ProfileFieldName, user_id};
use serde::Serialize;
use serde_json::{Value, json};
use tuwunel_core::{Result, config::Figment, result::NotFound};
use tuwunel_database::{Json, Map, deserialize_from_slice, serialize_key};

use super::{CLEAN, config, kinds};
use crate::{
	Services,
	integrity::{
		account_status::{Columns, scan as account_status},
		email_bindings::scan as email_bindings,
		token_expiry::scan as token_expiry,
	},
	migrations::{
		ADOPT_ACCOUNT_STATUS, ADOPT_EMAIL_BINDINGS,
		account_status::{adopt_deactivations, adopt_passwordless},
		email_bindings::adopt_email_bindings,
		fresh,
		import_conduit_profiles::{MARKER, import_profiles},
		marker_present,
		markers::{remove as remove_marker, remove_each as remove_markers},
		migrate,
		token_expiry::{
			ADOPT, RESTORE, Restore, adopt as adopt_token_expiry,
			restore as restore_token_expiry, restore_due,
		},
	},
	test_utils::fixture,
};

const EXPIRES: u64 = 1_600_000_000;

type TokenValue<'a> = (&'a UserId, &'a DeviceId, Option<u64>);

#[tokio::test]
async fn token_expiry_adoption_clears_the_finding() -> Result {
	let config = Figment::new()
		.merge(("admin.room.create", false))
		.merge(("well_known.client", "https://localhost"))
		.merge(("authentication.oidc.native_auth", true));

	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let origin = &services.db["userid_blurhash"];
	let (alice, bob) = (user_id!("@alice:localhost"), user_id!("@bob:localhost"));
	let (erin, frank) = (user_id!("@erin:localhost"), user_id!("@frank:localhost"));
	let gina = user_id!("@gina:localhost");
	let (first, second) = (device_id!("AAAAAAAAAA"), device_id!("AAAAAAAAAB"));
	let other = device_id!("BBBBBBBBBB");
	let padded_key = [serialize_key((gina, other))?.as_slice(), b"\xFFjunk"].concat();
	let padded_expiry = [EXPIRES.to_be_bytes().as_slice(), b"\xFF"].concat();

	fresh(services).await?;
	services.oauth.get_server()?;

	// Both of alice's devices name one token, so the first adoption decides the second.
	seed_origin(origin, alice, first, EXPIRES);
	seed_origin(origin, alice, second, EXPIRES.saturating_add(1));
	seed_token(services, alice, first, "shared-token", &(alice, first));
	seed_token(services, alice, second, "shared-token", &(alice, first));
	seed_origin(origin, bob, other, EXPIRES);
	seed_token(services, bob, other, "native-token", &(bob, other, None::<u64>));
	seed_origin(origin, user_id!("@carol:localhost"), other, EXPIRES);
	origin.insert(b"not a device", EXPIRES.to_be_bytes());
	origin.put_raw((erin, other), b"bad");
	seed_origin(origin, frank, other, EXPIRES);
	services.db["userdeviceid_token"].put_raw((frank, other), b"\xFE\xFD");

	// A release build reads this row from its leading records, so it is adopted.
	origin.insert(&padded_key, &padded_expiry);
	seed_token(services, gina, other, "padded-token", &(gina, other));

	assert_eq!(kinds(token_expiry(services, origin)).await?, [
		"extra-records",
		"unadopted-expiry",
		"unadopted-expiry",
		"unadopted-expiry",
		"unparsable-device",
		"unparsable-expiry",
		"unparsable-token",
	]);

	assert!(adopt_token_expiry(services, origin).await?);
	assert_eq!(kinds(token_expiry(services, origin)).await?, [
		"extra-records",
		"unparsable-device",
		"unparsable-expiry",
		"unparsable-token",
	]);

	assert_eq!(stored_expiry(services, "shared-token").await?, Some(EXPIRES));
	assert_eq!(stored_expiry(services, "padded-token").await?, Some(EXPIRES));
	assert_eq!(stored_expiry(services, "native-token").await?, None);
	assert!(matches!(restore_due(services)?, Restore::Finished));

	remove_markers(&services.db, [RESTORE, ADOPT])?;
	migrate(services, false).await?;

	assert!(marker_present(services, RESTORE).await?);
	assert!(marker_present(services, ADOPT).await?);

	Ok(())
}

#[tokio::test]
async fn token_expiry_waits_for_a_provider() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let origin = &services.db["userid_blurhash"];
	let (alice, bob) = (user_id!("@alice:localhost"), user_id!("@bob:localhost"));
	let device = device_id!("AAAAAAAAAA");

	fresh(services).await?;
	assert!(services.oauth.get_server().is_err());
	seed_origin(origin, alice, device, EXPIRES);
	seed_token(services, alice, device, "foreign-token", &(alice, device));
	seed_origin(origin, bob, device, EXPIRES);
	seed_token(services, bob, device, "stamped-token", &(bob, device, Some(EXPIRES)));

	assert_eq!(kinds(token_expiry(services, origin)).await?, [
		"unrefreshable-expiry",
		"waiting-for-provider",
	]);

	// Unfinished, so the ladder leaves the adoption's marker unstamped.
	assert!(!adopt_token_expiry(services, origin).await?);
	assert_eq!(stored_expiry(services, "foreign-token").await?, None);
	assert!(matches!(restore_due(services)?, Restore::Finished));

	restore_token_expiry(services, origin).await?;

	assert_eq!(kinds(token_expiry(services, origin)).await?, [
		"waiting-for-provider",
		"waiting-for-provider",
	]);

	assert!(!adopt_token_expiry(services, origin).await?);
	assert_eq!(stored_expiry(services, "stamped-token").await?, None);

	let stored = services.db["token_userdeviceid"]
		.get("stamped-token")
		.await?;

	assert_eq!(&*stored, b"@bob:localhost\xFFAAAAAAAAAA");

	Ok(())
}

fn seed_origin(origin: &Arc<Map>, user_id: &UserId, device_id: &DeviceId, expires: u64) {
	origin.put_raw((user_id, device_id), expires.to_be_bytes());
}

fn seed_token<V>(
	services: &Services,
	user_id: &UserId,
	device_id: &DeviceId,
	token: &str,
	value: &V,
) where
	V: Serialize,
{
	services.db["userdeviceid_token"].put_raw((user_id, device_id), token);
	services.db["token_userdeviceid"].raw_put(token, value);
}

async fn stored_expiry(services: &Services, token: &str) -> Result<Option<u64>> {
	let stored = services.db["token_userdeviceid"]
		.get(token)
		.await?;

	let (.., expires): TokenValue<'_> = deserialize_from_slice(&stored)?;

	Ok(expires)
}

#[tokio::test]
// clippy before 1.94 counts awaited futures as stack
#[rustversion::attr(
	before(1.94),
	allow(clippy::allow_attributes, clippy::large_stack_frames)
)]
async fn account_status_adoption_clears_the_finding() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let passwords = &services.db["userid_password"];
	let (deactivated, subjects) =
		(&services.db["userid_blurhash"], &services.db["userid_avatarurl"]);

	let columns = Columns {
		deactivated: Some(deactivated.clone()),
		subjects: Some(subjects.clone()),
	};

	fresh(services).await?;
	remove_marker(&services.db, ADOPT_ACCOUNT_STATUS)?;

	for (user_id, password) in [
		("@alice:localhost", "hash"),
		("@bob:localhost", ""),
		("@carol:localhost", ""),
		("@dave:localhost", ""),
		("@erin:localhost", "hash"),
		("@henry:localhost", "hash"),
	] {
		passwords.insert(user_id, password);
	}

	// A release build reads this key from its leading record, so it is adopted.
	deactivated.insert(b"@henry:localhost\xFFjunk", []);

	for marked in ["@alice:localhost", "@bob:localhost", "@dave:localhost", "@nobody:localhost"] {
		deactivated.insert(marked, []);
	}

	for (subject, localpart) in [
		("carol-sub", "carol"),
		("dave-sub", "dave"),
		("erin-sub", "erin"),
		("nul-sub", "nul\0localpart"),
	] {
		subjects.insert(subject, localpart);
	}

	deactivated.insert(b"not a user", []);
	subjects.insert(b"\xFE", "alice");

	assert_eq!(kinds(account_status(services, &columns)).await?, [
		"extra-records",
		"unadopted-deactivation",
		"unadopted-deactivation",
		"unadopted-passwordless",
		"unparsable-account",
		"unparsable-subject",
		"unusable-localpart",
	]);

	adopt_deactivations(services, deactivated).await?;
	adopt_passwordless(services, subjects, Some(deactivated)).await?;

	assert_eq!(kinds(account_status(services, &columns)).await?, [
		"extra-records",
		"unparsable-account",
		"unparsable-subject",
		"unusable-localpart",
	]);

	assert_eq!(&*passwords.get("@alice:localhost").await?, b"");
	assert_eq!(&*passwords.get("@henry:localhost").await?, b"");
	assert_eq!(&*passwords.get("@carol:localhost").await?, b"*");
	assert_eq!(&*passwords.get("@dave:localhost").await?, b"");
	assert_eq!(&*passwords.get("@erin:localhost").await?, b"hash");

	migrate(services, false).await?;

	assert!(marker_present(services, ADOPT_ACCOUNT_STATUS).await?);
	assert_eq!(kinds(account_status(services, &columns)).await?, CLEAN);

	Ok(())
}

#[tokio::test]
async fn email_binding_adoption_reads_its_own_writes() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let origin = &services.db["userid_blurhash"];
	let owners = &services.db["email_userid"];
	let alice = user_id!("@alice:localhost");

	fresh(services).await?;
	remove_marker(&services.db, ADOPT_EMAIL_BINDINGS)?;

	for user_id in [
		"@alice:localhost",
		"@bob:localhost",
		"@dave:localhost",
		"@erin:localhost",
		"@ivy:localhost",
	] {
		services.db["userid_password"].insert(user_id, "hash");
	}

	// Both of these fold onto one canonical address, which the first in key order takes.
	origin.insert("alice", "Fold@Example.org");
	origin.insert("bob", "fold@example.org");
	origin.insert("carol", "carol@example.org");
	origin.insert("dave", "not an address");
	origin.insert("erin", "erin@example.org");
	origin.insert("nul\0localpart", "nul@example.org");
	owners.insert("erin@example.org", "@frank:localhost");

	// A release build reads this key from its leading record, so it is adopted.
	origin.insert(b"ivy\xFFjunk", "ivy@example.org");

	origin.insert(b"\xFE", "junk@example.org");

	assert_eq!(kinds(email_bindings(services, origin)).await?, [
		"claimed-elsewhere",
		"extra-records",
		"unadopted-binding",
		"unadopted-binding",
		"unadopted-binding",
		"unparsable-binding",
		"unusable-address",
		"unusable-localpart",
	]);

	adopt_email_bindings(services, origin).await?;

	assert_eq!(kinds(email_bindings(services, origin)).await?, [
		"claimed-elsewhere",
		"claimed-elsewhere",
		"extra-records",
		"unparsable-binding",
		"unusable-address",
		"unusable-localpart",
	]);

	let threepid = &services.threepid;
	let bound = threepid
		.user_id_for_email("fold@example.org")
		.await?;

	let padded = threepid
		.user_id_for_email("ivy@example.org")
		.await?;

	assert_eq!(bound.as_deref(), Some(alice));
	assert_eq!(padded.as_deref(), Some(user_id!("@ivy:localhost")));

	// Carol's account makes the adoption reach her owner row, which does not decode.
	owners.insert("carol@example.org", b"\xFF");
	services.db["userid_password"].insert("@carol:localhost", "hash");

	assert_eq!(kinds(email_bindings(services, origin)).await?, [
		"claimed-elsewhere",
		"claimed-elsewhere",
		"extra-records",
		"unparsable-binding",
		"unparsable-owner",
		"unusable-address",
		"unusable-localpart",
	]);

	assert!(
		adopt_email_bindings(services, origin)
			.await
			.is_err()
	);

	migrate(services, false).await?;

	assert!(marker_present(services, ADOPT_EMAIL_BINDINGS).await?);
	assert_eq!(kinds(email_bindings(services, origin)).await?, CLEAN);

	Ok(())
}

#[tokio::test]
async fn conduit_profile_import_copies_each_field() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let (services, profile) = (&fixture.services, &fixture.services.profile);
	let source = &services.db["userid_blurhash"];
	let values = &services.db["useridprofilekey_value"];
	let (alice, bob) = (user_id!("@alice:localhost"), user_id!("@bob:localhost"));
	let (carol, dave) = (user_id!("@carol:localhost"), user_id!("@dave:localhost"));
	let (erin, frank) = (user_id!("@erin:localhost"), user_id!("@frank:localhost"));
	let (grace, heidi) = (user_id!("@grace:localhost"), user_id!("@heidi:localhost"));
	let (ivan, judy) = (user_id!("@ivan:localhost"), user_id!("@judy:localhost"));
	let unreadable_field_key = [grace.as_bytes(), b"\xFF\xFE"].concat();
	let rows: [(&[u8], &[u8]); 11] = [
		(
			alice.as_bytes(),
			br#"{"avatar_url":"mxc://localhost/alice","displayname":"Alice A","xyz.amorgan.blurhash":"LEHV6nWB2yk8"}"#,
		),
		(bob.as_bytes(), b"{}"),
		(carol.as_bytes(), br#"{"displayname":5,"m.tz":"Europe/Berlin"}"#),
		(dave.as_bytes(), b"\xFF"),
		(b"not a user id", b"{}"),
		(erin.as_bytes(), br#"{"avatar_url":"mxc://localhost/erin","displayname":"Erin C"}"#),
		(
			frank.as_bytes(),
			br#"{"org.example.flag":null,"org.example.pronouns":{"en":"they"}}"#,
		),
		(grace.as_bytes(), br#"{"displayname":"Grace C"}"#),
		(heidi.as_bytes(), br#"{"displayname":"Heidi C"}"#),
		(ivan.as_bytes(), br#"{"displayname":"Ivan C"}"#),
		(judy.as_bytes(), br#"{"displayname":"Judy C"}"#),
	];

	fresh(services).await?;

	for (key, value) in rows {
		source.insert(key, value);
	}

	// Erin's profile was edited here since an earlier import, and Grace holds a
	// field whose name this server cannot read.
	values.put((erin, "displayname"), Json("Erin T"));
	values.insert(&unreadable_field_key, br#""x""#);

	// A cleared profile and an erased account stay empty; a passwordless one imports.
	profile
		.set_displayname(heidi, Some("Heidi T"), None)
		.await?;

	profile.set_displayname(heidi, None, None).await?;
	services.users.create(ivan, None, None).await?;
	services.users.set_erased(judy);

	import_profiles(services, source).await?;

	let none: [ProfileFieldName; 0] = [];

	assert_eq!(profile.displayname(alice).await?, "Alice A");
	assert_eq!(profile.avatar_url(alice).await?.as_str(), "mxc://localhost/alice");
	assert_eq!(field_value(services, alice, "xyz.amorgan.blurhash").await?, "LEHV6nWB2yk8");
	assert_eq!(field_names(services, bob).await, none);
	assert_eq!(field_names(services, dave).await, none);
	assert_eq!(field_names(services, carol).await, [ProfileFieldName::TimeZone]);
	assert_eq!(profile.timezone(carol).await?, "Europe/Berlin");
	assert_eq!(field_names(services, erin).await, [ProfileFieldName::DisplayName]);
	assert_eq!(profile.displayname(erin).await?, "Erin T");
	assert!(profile.displayname(grace).await.is_not_found());
	assert_eq!(field_names(services, heidi).await, none);
	assert_eq!(profile.displayname(ivan).await?, "Ivan C");
	assert_eq!(field_names(services, judy).await, none);
	assert_eq!(field_value(services, frank, "org.example.flag").await?, Value::Null);
	assert_eq!(
		field_value(services, frank, "org.example.pronouns").await?,
		json!({"en": "they"})
	);

	Ok(())
}

async fn field_names(services: &Services, user_id: &UserId) -> Vec<ProfileFieldName> {
	services
		.profile
		.profile_field_names(user_id)
		.collect()
		.await
}

async fn field_value(services: &Services, user_id: &UserId, field: &str) -> Result<Value> {
	services
		.profile
		.profile_key(user_id, &field.into())
		.await
}

#[tokio::test]
async fn conduit_profile_import_needs_its_column() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	fresh(services).await?;
	migrate(services, false).await?;

	assert!(!marker_present(services, MARKER).await?);

	Ok(())
}
