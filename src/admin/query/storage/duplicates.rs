use futures::TryStreamExt;
use tuwunel_core::{Result, utils::stream::IterStream};

use super::locations;
use crate::admin_command;

#[admin_command]
pub(super) async fn query_storage_duplicates(
	&self,
	provider_a: String,
	provider_b: String,
) -> Result {
	let a = self.services.storage.provider(&provider_a)?;
	let b = self.services.storage.provider(&provider_b)?;
	let (a, b) = locations(a, b).await?;

	a.intersection(&b)
		.try_stream()
		.try_for_each(|item| writeln!(&self, "{item}"))
		.await
}
