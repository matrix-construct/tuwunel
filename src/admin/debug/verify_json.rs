use ruma::CanonicalJsonObject;
use tuwunel_core::{Result, err};

use crate::admin_command;

#[admin_command]
pub(super) async fn verify_json(&self) -> Result {
	let json = self.code_block()?.join("\n");

	let value = serde_json::from_str::<CanonicalJsonObject>(&json)
		.map_err(|e| err!("Invalid json: {e}"))?;

	self.services
		.server_keys
		.verify_json(&value, None)
		.await
		.map_err(|e| err!("Signature verification failed: {e}"))?;

	self.write_str("Signature correct").await
}
