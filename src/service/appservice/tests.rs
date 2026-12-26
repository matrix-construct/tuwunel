mod token;

#[cfg(unix)]
use std::os::unix::fs::symlink;
use std::{
	fs::{create_dir_all, remove_file, write},
	path::{Path, PathBuf},
};

use ruma::{
	api::appservice::{Namespaces, Registration, RegistrationInit},
	server_name,
};
use serde_json::json;
use tuwunel_core::{Result, config::Figment, utils::BoolExt};

use super::{
	IS_JOINED_SCOPE, RegistrationInfo, Registrations, claim_holder, destination,
	proxy::{Root, split_path},
	proxy_claim, receivers, socket_path,
};
use crate::{
	Service, Services,
	test_utils::{amend, appservice_registration, as_token_accepted, fixture, loaded_fixture},
};

const LIVEKIT_URL: &str = "http://lk-jwt-service:8080";
const INLINE_ID: &str = "inline";
const INLINE_TOKEN: &str = "inline_as_token";
const INLINE_NEXT: &str = "inline_as_token_next";
const DIR_ID: &str = "fromdir";
const DIR_TOKEN: &str = "fromdir_as_token";
const DIR_NEXT: &str = "fromdir_as_token_next";
const STORED_ID: &str = "stored";

#[test]
fn socket_urls() {
	for (url, expected) in [
		("unix:///run/a.sock", Some("/run/a.sock")),
		("unix:/run/a.sock", Some("/run/a.sock")),
		("UNIX:///run/a.sock", Some("/run/a.sock")),
		("unix:///run/my%20dir/a.sock", Some("/run/my%20dir/a.sock")),
		("http://127.0.0.1:1234", None),
	] {
		assert_eq!(socket_path(url).unwrap(), expected, "{url}");
	}

	for url in ["unix://run/a.sock", "unix:run/a.sock"] {
		assert!(socket_path(url).is_err(), "{url}");
	}
}

#[test]
fn destination_is_the_url_unless_absent_null_or_empty() {
	for (url, expected) in [
		(None, None),
		(Some("null"), None),
		(Some(""), None),
		(Some("http://127.0.0.1:1234"), Some("http://127.0.0.1:1234")),
		(Some("unix:///run/a.sock"), Some("unix:///run/a.sock")),
	] {
		let registration = registration(url, &[]);

		assert_eq!(destination(&registration), expected, "{url:?}");
	}
}

#[test]
fn senders_skip_a_registration_without_a_url() {
	let registrations: Registrations = [
		(None, "absent"),
		(Some("null"), "null"),
		(Some(""), "empty"),
		(Some("http://127.0.0.1:1234"), "bridge"),
	]
	.into_iter()
	.map(|(url, id)| {
		let info = registration_info(url, &[]).expect("valid registration");

		(id.to_owned(), info)
	})
	.collect();

	let urls: Vec<_> = receivers(&registrations)
		.map(|info| info.registration.url.as_deref())
		.collect();

	assert_eq!(urls, [Some("http://127.0.0.1:1234")]);
}

#[test]
fn known_scope_is_admitted() {
	let info = registration_info(None, &[IS_JOINED_SCOPE]).expect("known scope");

	assert_eq!(info.unknown_scope(), None);
	assert!(info.has_scope(IS_JOINED_SCOPE));
	assert!(!info.has_destination());
}

#[test]
fn unknown_scope_is_reported() {
	let stable = "urn:matrix:client:rooms:is_joined";
	let info = registration_info(None, &[IS_JOINED_SCOPE, stable]).expect("loads anyway");

	assert_eq!(info.unknown_scope(), Some(stable), "the stable scope is not known yet");
	assert!(info.has_scope(IS_JOINED_SCOPE), "the known scope is still granted");
}

#[test]
fn scope_is_granted_only_when_requested() {
	let info = registration_info(Some("http://127.0.0.1:1234"), &[]).expect("no scopes");

	assert!(!info.has_scope(IS_JOINED_SCOPE));
	assert!(info.has_destination());
}

#[test]
fn proxy_claim_keys_come_in_pairs() {
	assert_eq!(proxy_claim(&proxied(None, None)).unwrap(), None);

	for (prefix, url) in [(Some("rtc/livekit"), None), (None, Some(LIVEKIT_URL))] {
		assert!(proxy_claim(&proxied(prefix, url)).is_err(), "{prefix:?} {url:?}");
	}
}

#[test]
fn proxy_claim_prefix_must_be_allowed_exactly() {
	for prefix in ["rtc/livekit", "rtc/livekit/"] {
		let claim = proxy_claim(&proxied(Some(prefix), Some(LIVEKIT_URL))).unwrap();

		assert_eq!(claim, Some("rtc/livekit"), "{prefix}");
	}

	for prefix in [
		"",
		"/",
		"rtc",
		"rtc/",
		"rtc/livekit-2",
		"rtc/livekit/sub",
		"send",
		"/rtc/livekit",
	] {
		assert!(proxy_claim(&proxied(Some(prefix), Some(LIVEKIT_URL))).is_err(), "{prefix}");
	}
}

#[test]
fn proxy_claim_url_must_be_http_or_a_socket() {
	for url in ["", "/", "unix://run/a.sock", "ftp://lk-jwt-service", "lk-jwt-service:8080"] {
		assert!(proxy_claim(&proxied(Some("rtc/livekit"), Some(url))).is_err(), "{url}");
	}

	for url in ["unix:///run/lk.sock", "https://lk-jwt-service", LIVEKIT_URL] {
		let claim = proxy_claim(&proxied(Some("rtc/livekit"), Some(url))).unwrap();

		assert_eq!(claim, Some("rtc/livekit"), "{url}");
	}
}

#[test]
fn invalid_proxy_claim_loads_without_it() {
	let registration = proxied(Some("send"), Some(LIVEKIT_URL));
	let info = RegistrationInfo::new(registration, server_name!("a.test")).expect("loads anyway");

	assert_eq!(info.proxy_prefix, None);
	assert_eq!(info.proxy_url(), None);
	assert!(!info.proxy_covers("send"));
}

#[test]
fn valid_proxy_claim_covers_its_prefix_and_beneath() {
	let registration = proxied(Some("rtc/livekit/"), Some("http://lk-jwt-service:8080/"));
	let info = RegistrationInfo::new(registration, server_name!("a.test")).expect("valid claim");

	assert_eq!(info.proxy_url(), Some(LIVEKIT_URL));

	for remainder in ["rtc/livekit", "rtc/livekit/", "rtc/livekit/get_token"] {
		assert!(info.proxy_covers(remainder), "{remainder}");
	}

	for remainder in
		["", "rtc", "rtc/", "rtc/livekit-2", "rtc/livekitx/get_token", "x/rtc/livekit"]
	{
		assert!(!info.proxy_covers(remainder), "{remainder}");
	}

	assert_eq!(info.without_proxy_claim().proxy_url(), None);
}

#[test]
fn proxy_claim_holder_is_another_registration() {
	let claimed = |id: &str| {
		let registration = Registration {
			id: id.to_owned(),
			..proxied(Some("rtc/livekit"), Some(LIVEKIT_URL))
		};

		RegistrationInfo::new(registration, server_name!("a.test")).expect("valid claim")
	};

	let registrations: Registrations = [("first".to_owned(), claimed("first"))].into();

	assert_eq!(claim_holder(&registrations, &claimed("second")), Some("first"));
	assert_eq!(claim_holder(&registrations, &claimed("first")), None, "re-registering");

	let unclaimed = registration_info(None, &[]).expect("no claim");

	assert_eq!(claim_holder(&registrations, &unclaimed), None);
}

#[test]
fn proxy_paths_split_after_the_version() {
	for (path, expected) in [
		(
			"/_matrix/client/v1/rtc/livekit/get_token",
			Some((Root::Client, "rtc/livekit/get_token")),
		),
		(
			"/_matrix/client/unstable/io.element.msc4195/rtc/livekit",
			Some((Root::Client, "rtc/livekit")),
		),
		(
			"/_matrix/federation/v1/rtc/livekit/get_token",
			Some((Root::Federation, "rtc/livekit/get_token")),
		),
		("/_matrix/federation/v1/", Some((Root::Federation, ""))),
		("/_matrix/client/rtc/livekit/get_token", None),
		("/_matrix/client/v/rtc/livekit", None),
		("/_matrix/client/unstable//rtc/livekit", None),
		("/_matrix/client/unstable/rtc", None),
		("/_matrix/client/v1", None),
		("/_matrix/media/v1/rtc/livekit", None),
		("/_matrix/client", None),
	] {
		assert_eq!(split_path(path), expected, "{path}");
	}
}

#[tokio::test]
async fn reload_applies_a_changed_inline_registration() -> Result {
	let Some(fixture) = loaded_fixture(inline_config(INLINE_TOKEN)).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	assert!(as_token_accepted(services, INLINE_TOKEN).await);
	assert!(
		as_token_accepted(services, INLINE_NEXT)
			.await
			.is_false()
	);

	amend(services, |mut config| {
		config
			.appservice
			.get_mut(INLINE_ID)
			.expect("inline appservice")
			.as_token = INLINE_NEXT.to_owned();

		config
	})?;

	assert!(
		as_token_accepted(services, INLINE_TOKEN).await,
		"the live registry keeps the previous token until reload"
	);

	services.appservice.reload().await?;

	assert!(
		as_token_accepted(services, INLINE_TOKEN)
			.await
			.is_false()
	);

	assert!(as_token_accepted(services, INLINE_NEXT).await);

	Ok(())
}

#[tokio::test]
async fn reload_keeps_a_database_registration_and_drops_a_removed_inline_one() -> Result {
	let Some(fixture) = loaded_fixture(inline_config(INLINE_TOKEN)).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let appservice = &services.appservice;
	let stored = Registration {
		url: None,
		..appservice_registration(STORED_ID, Default::default())
	};

	let stored_token = stored.as_token.clone();

	appservice.register_appservice(stored).await?;

	assert!(as_token_accepted(services, INLINE_TOKEN).await);
	assert!(as_token_accepted(services, &stored_token).await);
	assert!(appservice.may_receive(), "the inline registration has a URL");

	amend(services, |mut config| {
		config.appservice.clear();
		config
	})?;

	appservice.reload().await?;

	assert!(appservice.may_receive().is_false(), "no registration left has a URL");

	assert!(
		as_token_accepted(services, INLINE_TOKEN)
			.await
			.is_false()
	);

	assert!(as_token_accepted(services, &stored_token).await);
	assert!(
		appservice
			.get_registration(INLINE_ID)
			.await
			.is_none()
	);

	assert!(
		appservice
			.get_registration(STORED_ID)
			.await
			.is_some()
	);

	Ok(())
}

#[tokio::test]
async fn reload_reads_appservice_dir_and_keeps_the_registry_when_refused() -> Result {
	let Some(fixture) = loaded_fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let appservice = &services.appservice;
	let dir = registration_dir(services)?;

	assert!(
		as_token_accepted(services, DIR_TOKEN)
			.await
			.is_false()
	);

	amend(services, |mut config| {
		config.appservice_dir = Some(dir.clone());
		config
	})?;

	appservice.reload().await?;

	assert!(as_token_accepted(services, DIR_TOKEN).await);

	write_registration(&dir, DIR_ID, DIR_NEXT)?;
	appservice.reload().await?;

	assert!(
		as_token_accepted(services, DIR_TOKEN)
			.await
			.is_false()
	);

	assert!(as_token_accepted(services, DIR_NEXT).await);

	let stored = appservice_registration(STORED_ID, Default::default());
	let stored_token = stored.as_token.clone();

	appservice.register_appservice(stored).await?;
	write_registration(&dir, DIR_ID, &stored_token)?;

	let refused = appservice.reload().await;

	assert!(refused.is_err(), "a directory token another id holds is refused");
	assert!(
		as_token_accepted(services, DIR_NEXT).await,
		"a refused reload keeps the previous directory registration"
	);
	assert!(as_token_accepted(services, &stored_token).await);

	Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn startup_passes_over_a_directory_entry_that_cannot_be_inspected() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let appservice = &services.appservice;
	let dir = registration_dir(services)?;

	symlink(dir.join("absent"), dir.join("removed.yaml"))?;
	amend(services, |mut config| {
		config.appservice_dir = Some(dir);
		config
	})?;

	let loaded = appservice.clone().worker().await;

	assert!(loaded.is_ok(), "an entry that cannot be inspected does not end the load");
	assert!(appservice.ready(), "appservice delivery waits on a successful load");
	assert!(as_token_accepted(services, DIR_TOKEN).await);

	Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn reload_keeps_a_directory_registration_whose_file_cannot_be_inspected() -> Result {
	let Some(fixture) = loaded_fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let dir = registration_dir(services)?;

	amend(services, |mut config| {
		config.appservice_dir = Some(dir.clone());
		config
	})?;

	services.appservice.reload().await?;

	assert!(as_token_accepted(services, DIR_TOKEN).await);

	let file = dir.join(format!("{DIR_ID}.yaml"));

	remove_file(&file)?;
	symlink(dir.join("absent"), &file)?;

	let refused = services.appservice.reload().await;

	assert!(refused.is_err(), "a registration file that cannot be inspected is refused");
	assert!(
		as_token_accepted(services, DIR_TOKEN).await,
		"a refused reload keeps the registration and its queue"
	);

	Ok(())
}

fn proxied(prefix: Option<&str>, url: Option<&str>) -> Registration {
	Registration {
		proxy_prefix: prefix.map(ToOwned::to_owned),
		proxy_url: url.map(ToOwned::to_owned),
		..registration(None, &[])
	}
}

fn registration_info(url: Option<&str>, scopes: &[&str]) -> Result<RegistrationInfo> {
	RegistrationInfo::new(registration(url, scopes), server_name!("a.test"))
}

fn registration(url: Option<&str>, scopes: &[&str]) -> Registration {
	let base: Registration = RegistrationInit {
		id: "bridge".to_owned(),
		url: url.map(ToOwned::to_owned),
		as_token: "as_token".to_owned(),
		hs_token: "hs_token".to_owned(),
		sender_localpart: "bridge_bot".to_owned(),
		namespaces: Namespaces::new(),
		rate_limited: None,
		protocols: None,
	}
	.into();

	let scopes = scopes
		.iter()
		.copied()
		.map(ToOwned::to_owned)
		.collect();

	Registration { scopes, ..base }
}

fn inline_config(token: &str) -> Figment {
	let registration = json!({
		"url": "http://inline.test",
		"as_token": token,
		"hs_token": "inline_hs_token",
		"sender_localpart": "inline_bot",
	});

	Figment::new().merge((format!("appservice.{INLINE_ID}"), registration))
}

/// Creates a registration directory holding one registration, `DIR_ID` with
/// `DIR_TOKEN`.
fn registration_dir(services: &Services) -> Result<PathBuf> {
	let dir = services
		.server
		.config
		.database_path
		.join("appservices");

	create_dir_all(&dir)?;
	write_registration(&dir, DIR_ID, DIR_TOKEN)?;

	Ok(dir)
}

fn write_registration(dir: &Path, id: &str, token: &str) -> Result {
	let yaml = format!(
		"id: {id}\nurl: null\nas_token: {token}\nhs_token: {id}_hs_token\nsender_localpart: \
		 {id}_bot\nnamespaces: {{}}\n"
	);

	write(dir.join(format!("{id}.yaml")), yaml)?;

	Ok(())
}
