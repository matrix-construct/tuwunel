use tuwunel_core::{Result, err};

use crate::admin_command;

#[admin_command]
pub(super) async fn sign_json(&self) -> Result {
	let json = self.code_block()?.join("\n");
	let mut value = serde_json::from_str(&json).map_err(|e| err!("Invalid json: {e}"))?;

	self.services.server_keys.sign_json(&mut value)?;

	let json_text = serde_json::to_string_pretty(&value)?;
	self.write_str(&json_text).await
}
