use ruma::api::appservice::Registration;
use tuwunel_core::{Result, err};

use crate::admin_command;

#[admin_command]
pub(super) async fn appservice_register(&self) -> Result {
	let yaml = self.code_block()?.join("\n");

	let registration: Registration = serde_yaml::from_str(&yaml)
		.map_err(|e| err!("Could not parse appservice config as YAML: {e}"))?;

	let id = registration.id.clone();

	self.services
		.appservice
		.register_appservice(registration)
		.await
		.map_err(|e| err!("Failed to register appservice: {e}"))?;

	write!(self, "Appservice registered with ID: {id}").await
}
