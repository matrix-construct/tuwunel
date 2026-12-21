//! Reloading appservice registrations after the configuration changes.

use std::{fs, path::Path};

use serde_json::json;
use tuwunel_core::{Result, config::Figment, utils::BoolExt};

use crate::{
	Service as _,
	test_utils::{amend, appservice_registration, fixture},
};

const INLINE_ID: &str = "inline";
const INLINE_TOKEN: &str = "inline_as_token";
const INLINE_NEXT: &str = "inline_as_token_next";
const DIR_ID: &str = "fromdir";
const DIR_TOKEN: &str = "fromdir_as_token";
const DIR_NEXT: &str = "fromdir_as_token_next";
const STORED_ID: &str = "stored";

#[tokio::test]
async fn reload_applies_inline_and_directory_registrations() -> Result {
	let Some(fixture) = fixture(inline_config(INLINE_TOKEN)).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let appservice = &services.appservice;

	appservice.clone().worker().await?;

	assert!(authenticates(appservice, INLINE_TOKEN).await);
	assert!(
		authenticates(appservice, INLINE_NEXT)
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
		authenticates(appservice, INLINE_TOKEN).await,
		"the live registry keeps the previous token until reload"
	);

	appservice.reload().await?;

	assert!(
		authenticates(appservice, INLINE_TOKEN)
			.await
			.is_false()
	);
	assert!(authenticates(appservice, INLINE_NEXT).await);

	Ok(())
}

#[tokio::test]
async fn reload_keeps_a_database_registration_and_drops_a_removed_inline_one() -> Result {
	let Some(fixture) = fixture(inline_config(INLINE_TOKEN)).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let appservice = &services.appservice;
	let stored = appservice_registration(STORED_ID, Default::default());
	let stored_token = stored.as_token.clone();

	appservice.clone().worker().await?;
	appservice.register_appservice(stored).await?;

	assert!(authenticates(appservice, INLINE_TOKEN).await);
	assert!(authenticates(appservice, &stored_token).await);

	amend(services, |mut config| {
		config.appservice.clear();
		config
	})?;
	appservice.reload().await?;

	assert!(
		authenticates(appservice, INLINE_TOKEN)
			.await
			.is_false()
	);
	assert!(authenticates(appservice, &stored_token).await);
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
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let appservice = &services.appservice;
	let dir = services
		.server
		.config
		.database_path
		.join("appservices");

	fs::create_dir_all(&dir)?;
	write_registration(&dir, DIR_ID, DIR_TOKEN)?;

	appservice.clone().worker().await?;

	assert!(
		authenticates(appservice, DIR_TOKEN)
			.await
			.is_false()
	);

	amend(services, |mut config| {
		config.appservice_dir = Some(dir.clone());
		config
	})?;
	appservice.reload().await?;

	assert!(authenticates(appservice, DIR_TOKEN).await);

	write_registration(&dir, DIR_ID, DIR_NEXT)?;
	appservice.reload().await?;

	assert!(
		authenticates(appservice, DIR_TOKEN)
			.await
			.is_false()
	);
	assert!(authenticates(appservice, DIR_NEXT).await);

	let stored = appservice_registration(STORED_ID, Default::default());
	let stored_token = stored.as_token.clone();

	appservice.register_appservice(stored).await?;
	write_registration(&dir, DIR_ID, &stored_token)?;

	let refused = appservice.reload().await;

	assert!(refused.is_err(), "a directory token another id holds is refused");
	assert!(
		authenticates(appservice, DIR_NEXT).await,
		"a refused reload keeps the previous directory registration"
	);
	assert!(authenticates(appservice, &stored_token).await);

	Ok(())
}

fn inline_config(token: &str) -> Figment {
	Figment::new().merge((
		format!("appservice.{INLINE_ID}"),
		json!({
			"as_token": token,
			"hs_token": "inline_hs_token",
			"sender_localpart": "inline_bot",
		}),
	))
}

fn write_registration(dir: &Path, id: &str, token: &str) -> Result {
	let yaml = format!(
		"id: {id}\nurl: null\nas_token: {token}\nhs_token: {id}_hs_token\nsender_localpart: \
		 {id}_bot\nnamespaces: {{}}\n"
	);

	fs::write(dir.join(format!("{id}.yaml")), yaml)?;

	Ok(())
}

async fn authenticates(appservice: &super::Service, token: &str) -> bool {
	appservice
		.find_from_access_token(token)
		.await
		.is_ok()
}
