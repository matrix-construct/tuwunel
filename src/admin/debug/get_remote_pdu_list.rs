use ruma::{EventId, OwnedServerName};
use tuwunel_core::{Err, Result, warn};

use crate::admin_command;

#[admin_command]
pub(super) async fn get_remote_pdu_list(&self, server: OwnedServerName, force: bool) -> Result {
	self.services.server.config.require_federation()?;

	if server == self.services.globals.server_name() {
		return Err!(
			"Not allowed to send federation requests to ourselves. Please use `get-pdu` for \
			 fetching local PDUs from the database.",
		);
	}

	let event_ids = self
		.code_block()?
		.iter()
		.filter_map(|line| EventId::parse(line).ok());

	let mut failed_count: usize = 0;
	let mut success_count: usize = 0;

	for event_id in event_ids {
		let result = self
			.get_remote_pdu(event_id, server.clone())
			.await;

		if !force {
			result?;
		} else if let Err(e) = result {
			warn!("Failed to get remote PDU, ignoring error: {e}");
			failed_count = failed_count.saturating_add(1);
			continue;
		}

		success_count = success_count.saturating_add(1);
	}

	let out =
		format!("Fetched {success_count} remote PDUs successfully with {failed_count} failures");

	self.write_str(&out).await
}
