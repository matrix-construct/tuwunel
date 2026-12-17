use tuwunel_core::{Result, utils::time::now_millis};

use crate::admin_command;

#[admin_command]
pub(super) async fn advance_count(&self, floor: Option<u64>) -> Result {
	let floor = floor.unwrap_or_else(now_millis);
	let prev = self.services.globals.advance_count(floor)?;

	if prev >= floor {
		write!(self, "Left the count at {prev}, already at or past {floor}.").await
	} else {
		write!(self, "Advanced the count from {prev} to {floor}.").await
	}
}
