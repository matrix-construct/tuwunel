use std::{fs::write, iter::once, path::Path, sync::Arc};

use tuwunel_core::{Config, Error, Result, config::Figment, utils::BoolExt};

use crate::test_utils::{as_token_accepted, loaded_fixture};

#[tokio::test]
async fn rejected_hierarchy_reload_preserves_published_configuration() -> Result {
	let Some(fixture) = loaded_fixture(Figment::new()).await? else {
		return Ok(());
	};

	let service = &fixture.services.config;
	let initial = service.server.config.clone();
	let path = initial
		.database_path
		.join("hierarchy-reload.toml");

	let header = header(&initial);

	write_config(&path, &header, "[global.rocksdb]\nmax_log_files = 17\n")?;
	let replaced = service.reload(once(path.as_path())).await?;
	let published = service.server.config.clone();

	assert!(Arc::ptr_eq(&initial, &replaced));
	assert!(!Arc::ptr_eq(&initial, &published));
	assert_eq!(published.rocksdb.max_log_files, 17);

	for (input, key) in [
		(
			"rocksdb_checksums = true\n[global.rocksdb]\nchecksums = false\nmax_log_files = 31\n",
			"rocksdb_checksums",
		),
		("[global.rocksdb]\nchecksums = 'invalid'\nmax_log_files = 31\n", "checksums"),
		(
			"[global.rocksdb]\nunknown_option = true\nmax_log_files = 31\n",
			"rocksdb.unknown_option",
		),
	] {
		write_config(&path, &header, input)?;
		let error = service
			.reload(once(path.as_path()))
			.await
			.err()
			.expect("invalid hierarchy must fail reload")
			.to_string();

		assert!(error.contains(key), "{error}");

		let retained = service.server.config.clone();

		assert!(Arc::ptr_eq(&published, &retained), "failure published a replacement");
		assert_eq!(retained.rocksdb.max_log_files, 17);
	}

	write_config(&path, &header, "[global.rocksdb]\nmax_log_files = 29\n")?;
	let replaced = service.reload(once(path.as_path())).await?;
	let recovered = service.server.config.clone();

	assert!(Arc::ptr_eq(&published, &replaced));
	assert!(!Arc::ptr_eq(&published, &recovered));
	assert_eq!(recovered.rocksdb.max_log_files, 29);
	assert_eq!(published.rocksdb.max_log_files, 17);

	Ok(())
}

#[tokio::test]
async fn a_reload_applies_its_appservices_or_keeps_the_previous_ones() -> Result {
	let Some(fixture) = loaded_fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let service = &services.config;
	let path = service
		.server
		.config
		.database_path
		.join("appservice-reload.toml");

	let header = header(&service.server.config);

	write_config(&path, &header, &inline_appservice("bridge", "first_as_token"))?;
	service.reload(once(path.as_path())).await?;

	assert!(as_token_accepted(services, "first_as_token").await);

	let refused = format!(
		"{}id = \"other\"\n[global.rocksdb]\nmax_log_files = 23\n",
		inline_appservice("bridge", "next_as_token")
	);

	write_config(&path, &header, &refused)?;
	let error = service
		.reload(once(path.as_path()))
		.await
		.err()
		.expect("a mismatched id must refuse the appservices")
		.to_string();

	assert!(
		error.starts_with(
			"Configuration reloaded, but kept the previous appservice registrations"
		),
		"{error}"
	);

	assert_eq!(
		service.server.config.rocksdb.max_log_files, 23,
		"the configuration is published"
	);

	assert!(
		as_token_accepted(services, "first_as_token").await,
		"the previous registration stays in service"
	);

	assert!(
		as_token_accepted(services, "next_as_token")
			.await
			.is_false()
	);

	Ok(())
}

/// A provider edited in the configuration answers with its new settings after a
/// reload, though its old ones were cached.
///
/// It does so too when the same reload refuses the appservice registrations,
/// since the new configuration is published by then.
#[tokio::test]
async fn a_reload_applies_an_edited_identity_provider() -> Result {
	let Some(fixture) = loaded_fixture(Figment::new()).await? else {
		return Ok(());
	};

	let service = &fixture.services.config;
	let providers = &fixture.services.oauth.providers;
	let path = service
		.server
		.config
		.database_path
		.join("provider-reload.toml");

	let header = header(&service.server.config);
	let settings = async || {
		let provider = providers.get("idp").await?;
		let callback = provider.callback_url.map(String::from);

		Ok::<_, Error>((callback, provider.trusted))
	};

	let applied = async |callback_url: &str, trusted| {
		write_config(&path, &header, &identity_provider(callback_url, trusted))?;
		service.reload(once(path.as_path())).await?;

		assert_eq!(settings().await?, (Some(callback_url.to_owned()), trusted));

		Ok::<_, Error>(())
	};

	applied("https://first.example/", false).await?;
	applied("https://second.example/", true).await?;

	let refused = format!(
		"{}{}id = \"other\"\n",
		identity_provider("https://third.example/", false),
		inline_appservice("bridge", "as_token"),
	);

	write_config(&path, &header, &refused)?;
	service
		.reload(once(path.as_path()))
		.await
		.err()
		.expect("a mismatched id must refuse the appservices");

	assert_eq!(settings().await?, (Some("https://third.example/".to_owned()), false));

	Ok(())
}

fn header(config: &Config) -> String {
	format!(
		"[global]\nserver_name = {:?}\ndatabase_path = {:?}\nerror_on_unknown_config_opts = \
		 true\n",
		config.server_name.as_str(),
		config.database_path,
	)
}

fn write_config(path: &Path, header: &str, body: &str) -> Result {
	write(path, format!("{header}{body}"))?;

	Ok(())
}

fn inline_appservice(id: &str, as_token: &str) -> String {
	format!("[global.appservice.{id}]\nas_token = {as_token:?}\nhs_token = \"{id}_hs_token\"\n")
}

fn identity_provider(callback_url: &str, trusted: bool) -> String {
	// Discovery is off, so configuring the provider sends no request.
	format!(
		"[[global.identity_provider]]\nbrand = \"keycloak\"\nclient_id = \"idp\"\nclient_secret = \
		 \"secret\"\nissuer_url = \"https://idp.example\"\ndiscovery = false\ncallback_url = \
		 {callback_url:?}\ntrusted = {trusted}\n"
	)
}
