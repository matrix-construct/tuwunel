use tuwunel_core::Result;

use crate::admin_command;

#[admin_command]
/// Print process-lifetime antispam receiver verdict counters.
///
/// Difference two snapshots to observe activity over an interval.
pub(super) async fn antispam_metrics(&self) -> Result {
	let metrics = self.services.antispam.metrics();
	let out = format!(
		"Antispam verdict counters are process-lifetime totals of receiver asks, one verdict \
		 per receiver asked, summed over receivers. A join a route retries is asked again, so \
		 they count asks, not client requests. Two snapshots should be differenced to obtain an \
		 interval.\n\n```rs\n{metrics:#?}\n```"
	);

	self.write_str(&out).await
}
