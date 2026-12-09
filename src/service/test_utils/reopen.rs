//! Builds servers that open a fixture's database a second time, in another mode.
//!
//! Each shares the fixture's runtime, logging and metrics, and names only the
//! fixture's database path and server name, so a test can hold a read-only or
//! secondary engine beside the writable one.

use std::sync::Arc;

use tuwunel_core::{
	Result, Server,
	config::{Config, Figment, Sources},
	log::{LogLevelReloadHandles, Logging},
};

pub(crate) fn readonly_server(server: &Server) -> Result<Arc<Server>> {
	open_server(server, "rocksdb.read_only")
}

/// Builds a server that opens the fixture's database with one boolean setting
/// enabled.
///
/// `mode` is that setting's dotted key, such as `rocksdb.read_only` or
/// `rocksdb.secondary`. The server keeps the fixture's server name and database
/// path; every other setting takes its default.
pub(crate) fn open_server(server: &Server, mode: &str) -> Result<Arc<Server>> {
	let raw = Figment::new()
		.merge(("server_name", server.config.server_name.as_str()))
		.merge(("database_path", &server.config.database_path))
		.merge((mode, true));

	let config = Config::new(&raw)?;
	let logging = Logging {
		subscriber: server.log.subscriber.clone(),
		reload: LogLevelReloadHandles::default(),
		capture: server.log.capture.clone(),
	};

	let server = Server::new(
		config,
		Sources::default(),
		Some(server.runtime()),
		logging,
		server.metrics.clone(),
	);

	Ok(Arc::new(server))
}
