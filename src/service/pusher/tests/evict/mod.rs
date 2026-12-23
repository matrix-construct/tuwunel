//! A registration without `append` deletes other users' pushers of its
//! pushkey, app and kind, found through the pushkey's index.
//!
//! Every registration here goes through `set_pusher`, so the index is written
//! as a client's registration writes it. Rows the index never saw are written
//! as literal bytes.

use std::{
	pin::{Pin, pin},
	time::Duration,
};

use futures::FutureExt;
#[cfg(feature = "email")]
use ruma::api::error::ErrorKind;
use ruma::{
	UserId,
	api::client::push::{Pusher, set_pusher::v3::PusherAction},
	room_id, user_id,
};
use serde_json::{Value as JsonValue, from_slice, from_value, json};
use tokio::time::timeout;
use tuwunel_core::{Result, config::Figment};
use tuwunel_matrix::pdu::RawPduId;

use super::{device_for as device, has_pusher};
use crate::{
	Services,
	migrations::{SEED_PUSHKEYSENDER_PUSHER, fresh, markers::remove as remove_marker, migrate},
	test_utils::{alice, bob, create_devices, fixture},
};

struct Registration<'a> {
	pushkey: &'a str,
	app_id: &'a str,
	kind: &'a str,
	data: JsonValue,
	append: bool,
}

const PUSHKEY: &str = "shared-pushkey";

const APP_ID: &str = "org.example.app";

const UNINDEXED_ROW: &[u8] = br#"{"pushkey":"shared-pushkey","app_id":"org.example.app","kind":"http","data":{"url":"https://push.example.org/_matrix/push/v1/notify"},"app_display_name":"Tuwunel Test","device_display_name":"Phone","lang":"en"}"#;

const INCOMPLETE_ROW: &[u8] = br#"{"pushkey":"shared-pushkey","app_id":"org.example.app"}"#;

/// Another user's registration of the same pushkey, app and kind deletes the
/// first user's pusher.
///
/// The spec requires it of a registration without `append`.
#[tokio::test]
async fn a_registration_without_append_evicts_another_users_pusher() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	create_users(services).await?;

	post(services, alice(), http(PUSHKEY)).await?;
	post(services, bob(), http(PUSHKEY)).await?;

	assert!(!has_pusher(services, alice(), PUSHKEY).await, "alice's was evicted");
	assert!(has_pusher(services, bob(), PUSHKEY).await, "bob's was stored");

	Ok(())
}

/// Both first registrations queue before either can scan the empty index.
///
/// A post can also wait on database I/O. Probing after each release shows
/// that the next post was already waiting for the pushkey lock.
#[tokio::test]
async fn concurrent_first_registrations_leave_only_the_second_pusher() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	create_users(services).await?;

	let lock = || services.pusher.registration_locks.lock(PUSHKEY);
	let held = lock().await;
	let first = pin!(post(services, alice(), http(PUSHKEY)));
	let second = pin!(post(services, bob(), http(PUSHKEY)));
	let first = waiting(first);
	let second = waiting(second);

	drop(held);
	assert!(lock().now_or_never().is_none(), "alice queued for the pushkey");

	timeout(Duration::from_secs(5), async {
		first.await?;
		assert!(lock().now_or_never().is_none(), "bob queued for the pushkey");
		second.await
	})
	.await
	.expect("both registrations finish")?;

	assert!(!has_pusher(services, alice(), PUSHKEY).await);
	assert!(!indexed(services, alice()).await);
	assert!(has_pusher(services, bob(), PUSHKEY).await);
	assert!(indexed(services, bob()).await);

	Ok(())
}

/// A registration with `append` keeps the other users' pushers.
///
/// This is how several accounts share one browser subscription.
#[tokio::test]
async fn a_registration_with_append_keeps_both() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	create_users(services).await?;

	post(services, alice(), http(PUSHKEY)).await?;
	post(services, bob(), Registration { append: true, ..http(PUSHKEY) }).await?;

	assert!(has_pusher(services, alice(), PUSHKEY).await, "alice's stays");
	assert!(has_pusher(services, bob(), PUSHKEY).await, "bob's was stored");

	Ok(())
}

/// Only a pusher of the same app and kind is evicted.
///
/// A custom kind matches by its name, so two custom kinds of one app stay
/// apart.
#[tokio::test]
async fn only_the_same_app_and_kind_is_evicted() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	create_users(services).await?;
	let other_app = Registration {
		app_id: "org.example.other",
		..http("other-app")
	};

	post(services, alice(), http("other-app")).await?;
	post(services, bob(), other_app).await?;
	post(services, alice(), custom("other-kind", "org.example.one")).await?;
	post(services, bob(), http("other-kind")).await?;
	post(services, alice(), custom("other-custom", "org.example.one")).await?;
	post(services, bob(), custom("other-custom", "org.example.two")).await?;
	post(services, alice(), custom("same-custom", "org.example.one")).await?;
	post(services, bob(), custom("same-custom", "org.example.one")).await?;

	assert!(has_pusher(services, alice(), "other-app").await, "another app is kept");
	assert!(has_pusher(services, alice(), "other-kind").await, "another kind is kept");
	assert!(
		has_pusher(services, alice(), "other-custom").await,
		"another custom kind is kept"
	);
	assert!(!has_pusher(services, alice(), "same-custom").await, "the same custom kind went");

	Ok(())
}

/// A registration refused by its own checks evicts nothing.
///
/// Mail is enabled, so Bob's registration of Alice's address is refused as
/// unbound, and Alice's email pusher survives. A build without the `email`
/// feature refuses the mail settings.
#[cfg(feature = "email")]
#[tokio::test]
async fn a_refused_registration_evicts_nothing() -> Result {
	const ADDRESS: &str = "alice@example.org";
	const ROW: &[u8] = br#"{"pushkey":"alice@example.org","app_id":"org.example.app","kind":"email","data":{},"app_display_name":"Tuwunel Test","device_display_name":"Phone","lang":"en"}"#;

	let mail = Figment::new()
		.merge(("smtp.connection_uri", "smtp://127.0.0.1:9"))
		.merge(("smtp.sender", "noreply@localhost"));

	let Some(fixture) = fixture(mail).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	create_users(services).await?;
	let email = Registration {
		kind: "email",
		data: json!({}),
		..http(ADDRESS)
	};

	services.db["senderkey_pusher"].put_raw((alice(), ADDRESS), ROW);
	services.db["pushkeysender_pusher"].put_raw((ADDRESS, alice()), []);

	let refused = post(services, bob(), email).await;

	assert!(
		refused.is_err_and(|error| error.kind() == ErrorKind::ThreepidNotFound),
		"bob's email pusher is refused for the unbound address"
	);

	assert!(has_pusher(services, alice(), ADDRESS).await, "alice's email pusher stays");

	Ok(())
}

/// Another user's row that does not decode is kept, and the registration
/// stands.
///
/// Nothing is delivered through such a row, so it must not refuse the
/// registrant.
#[tokio::test]
#[tracing::instrument(level = "debug")]
async fn an_undecodable_candidate_is_kept() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let rows = &services.db["senderkey_pusher"];

	create_users(services).await?;
	rows.put_raw((alice(), PUSHKEY), INCOMPLETE_ROW);
	services.db["pushkeysender_pusher"].put_raw((PUSHKEY, alice()), []);

	let registered = post(services, bob(), http(PUSHKEY)).await;

	assert!(registered.is_ok(), "alice's row refused bob: {registered:?}");
	assert_eq!(&*rows.qry(&(alice(), PUSHKEY)).await?, INCOMPLETE_ROW, "alice's row is kept");
	assert!(indexed(services, alice()).await, "alice stays indexed");
	assert!(has_pusher(services, bob(), PUSHKEY).await, "bob's was stored");

	Ok(())
}

/// A registration fails when the pushkey's index cannot be read, before it
/// deletes or stores a pusher.
///
/// Passing over the row could leave another user's pusher active beside the
/// new one.
#[tokio::test]
#[tracing::instrument(level = "debug")]
async fn an_unreadable_index_row_fails_the_registration() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	create_users(services).await?;
	post(services, alice(), http(PUSHKEY)).await?;
	services.db["pushkeysender_pusher"].put_raw((PUSHKEY, "not a user"), []);

	let registered = post(services, bob(), http(PUSHKEY)).await;

	assert!(registered.is_err(), "the unreadable index row was passed over");
	assert!(has_pusher(services, alice(), PUSHKEY).await, "alice's was deleted");
	assert!(!has_pusher(services, bob(), PUSHKEY).await, "bob's was stored");

	Ok(())
}

/// A registration without `append` never deletes the registrant's own pusher.
///
/// A suppressed push must remain queued across the re-registration, which
/// deleting the pusher would clear.
#[tokio::test]
async fn a_registration_never_evicts_its_own_pusher() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	create_users(services).await?;
	let room = room_id!("!evict:localhost");
	let pdu_id = RawPduId::from(&[1_u8; 16][..]);

	post(services, alice(), http(PUSHKEY)).await?;
	services
		.pusher
		.queue_suppressed_push(alice(), PUSHKEY, room, pdu_id);

	post(services, alice(), http(PUSHKEY)).await?;

	let kept = services
		.pusher
		.suppressed_for_pushkey(alice(), PUSHKEY)
		.count();

	assert_eq!(kept, 1, "its suppressed push was not cleared");
	assert!(has_pusher(services, alice(), PUSHKEY).await, "its pusher stays");

	Ok(())
}

/// Migration adds earlier registrations even when the pushkey already has an owner in the index.
///
/// Once stamped, the migration must leave a subsequently deleted index entry absent.
#[tokio::test]
async fn legacy_and_indexed_pushers_are_evicted_together() -> Result {
	let config = Figment::new().merge(("admin.room.create", false));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let carol = user_id!("@carol:localhost");
	let foreign_lineage = false;

	fresh(services).await?;
	remove_marker(&services.db, SEED_PUSHKEYSENDER_PUSHER)?;
	create_users(services).await?;
	create_devices(&services.users, carol, &[device(carol)]).await?;

	post(services, bob(), http(PUSHKEY)).await?;
	services.db["senderkey_pusher"].put_raw((alice(), PUSHKEY), UNINDEXED_ROW);

	migrate(services, foreign_lineage).await?;

	for user in [alice(), bob()] {
		assert!(has_pusher(services, user, PUSHKEY).await, "{user} keeps the pusher");
		assert!(indexed(services, user).await, "{user} is indexed");
	}

	post(services, carol, http(PUSHKEY)).await?;

	for user in [alice(), bob()] {
		assert!(!has_pusher(services, user, PUSHKEY).await, "{user} was evicted");
		assert!(!indexed(services, user).await, "{user} left the index");
	}

	assert!(has_pusher(services, carol, PUSHKEY).await);
	assert!(indexed(services, carol).await);

	services.db["pushkeysender_pusher"].del((PUSHKEY, carol));
	migrate(services, foreign_lineage).await?;

	assert!(!indexed(services, carol).await);

	Ok(())
}

/// Eviction judges the pusher stored when it holds the pusher's lock, not the
/// one the index named.
///
/// Alice's matching pusher is replaced by one of another app while eviction
/// waits for her lock, and the replacement is kept. Evicting it as a match
/// then deletes it within the lock it holds.
#[tokio::test]
async fn eviction_checks_the_locked_replacement() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let pusher = &services.pusher;
	let rows = &services.db["senderkey_pusher"];
	let alice = alice();
	let other_app = "org.example.other";

	create_users(services).await?;
	post(services, alice, Registration { app_id: other_app, ..http(PUSHKEY) }).await?;

	let replacement = rows.qry(&(alice, PUSHKEY)).await?.to_vec();
	let matching: Pusher = from_slice(UNINDEXED_ROW)?;

	post(services, alice, http(PUSHKEY)).await?;

	let held = pusher.email_lock(alice, PUSHKEY).await;
	let eviction = pin!(pusher.evict_candidate(alice, &matching));
	let eviction = waiting(eviction);

	rows.put_raw((alice, PUSHKEY), &replacement);
	drop(held);

	let probe = pusher.email_lock(alice, PUSHKEY).now_or_never();

	assert!(probe.is_none(), "eviction is queued for the lock");

	let finished = timeout(Duration::from_secs(5), eviction).await;
	let kept = pusher.get_pusher(alice, PUSHKEY).await?;

	finished.expect("eviction takes the lock once released")?;
	assert_eq!(kept.ids.app_id, other_app, "the replacement was kept");
	assert!(indexed(services, alice).await, "its index row was kept");

	timeout(Duration::from_secs(5), pusher.evict_candidate(alice, &kept))
		.await
		.expect("eviction does not wait on its own lock")?;

	assert!(!has_pusher(services, alice, PUSHKEY).await, "the locked match was deleted");

	Ok(())
}

/// Polls a future once and hands it back, checking it is still waiting.
fn waiting<F: Future>(mut future: Pin<&mut F>) -> Pin<&mut F> {
	assert!(future.as_mut().now_or_never().is_none(), "it finished without waiting");

	future
}

/// A registration writes the pushkey's index row and a removal deletes it.
///
/// A stale index row would be harmless to eviction, which reads each pusher
/// again, so only a direct read shows the delete.
#[tokio::test]
async fn a_removed_pusher_leaves_no_index_row() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	create_users(services).await?;
	let delete: PusherAction = from_value(json!({
		"app_id": APP_ID,
		"pushkey": PUSHKEY,
		"kind": null,
	}))?;

	post(services, alice(), http(PUSHKEY)).await?;

	assert!(indexed(services, alice()).await, "the registration indexed it");

	services
		.pusher
		.set_pusher(alice(), device(alice()), &delete)
		.await?;

	assert!(!indexed(services, alice()).await, "the removal deleted the index row");

	Ok(())
}

async fn create_users(services: &Services) -> Result {
	create_devices(&services.users, alice(), &[device(alice())]).await?;
	create_devices(&services.users, bob(), &[device(bob())]).await
}

async fn post(services: &Services, user: &UserId, registration: Registration<'_>) -> Result {
	let Registration { pushkey, app_id, kind, data, append } = registration;
	let action = from_value(json!({
		"kind": kind,
		"app_id": app_id,
		"pushkey": pushkey,
		"app_display_name": "Tuwunel Test",
		"device_display_name": "Phone",
		"lang": "en",
		"data": data,
		"append": append,
	}))?;

	services
		.pusher
		.set_pusher(user, device(user), &action)
		.await?;

	Ok(())
}

fn http(pushkey: &str) -> Registration<'_> {
	Registration {
		pushkey,
		app_id: APP_ID,
		kind: "http",
		data: json!({ "url": "https://push.example.org/_matrix/push/v1/notify" }),
		append: false,
	}
}

fn custom<'a>(pushkey: &'a str, kind: &'a str) -> Registration<'a> {
	Registration { kind, data: json!({}), ..http(pushkey) }
}

async fn indexed(services: &Services, user: &UserId) -> bool {
	services.db["pushkeysender_pusher"]
		.qry(&(PUSHKEY, user))
		.await
		.is_ok()
}
