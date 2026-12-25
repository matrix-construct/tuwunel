use std::{path::Path, sync::Arc};

use http::StatusCode;
use ruma::api::error::{ErrorKind, ResourceLimitExceededErrorData};
use tuwunel_core::{
	Err, Result, config::StorageProvider, defer, extract_variant, implement, smallvec::SmallVec,
	utils::sys::storage::available_space, warn,
};

use crate::storage::Provider;

// an upload is nearly always written to one provider
type Providers = SmallVec<[Arc<Provider>; 1]>;

/// Refuse an upload while storage it would be written to is short of space.
///
/// The refusal names the server's support address, or nothing when none is
/// configured.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub async fn check_upload_space(&self) -> Result {
	if !self.storage_is_short().await? {
		return Ok(());
	}

	let admin_contact = self
		.services
		.config
		.well_known
		.support_uri()
		.unwrap_or_default();

	let data = ResourceLimitExceededErrorData::new(admin_contact);
	let kind = ErrorKind::ResourceLimitExceeded(data);
	let message = "The server is short of storage space and is not accepting uploads.".into();
	let status = StatusCode::FORBIDDEN;

	Err!(Request(kind, message, status))
}

/// Whether storage that new media is written to is short of space.
///
/// Each local storage provider media is written to is asked for the space
/// available on its filesystem, and any with less than
/// `media.upload_min_free_space` is short. A provider that is not a directory
/// has no such figure, and one that cannot be read is not short.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn storage_is_short(&self) -> Result<bool> {
	let min_free_space = self.services.config.media.upload_min_free_space;

	if min_free_space == 0 {
		return Ok(false);
	}

	let providers: Providers = self
		.upload_providers()
		.filter(|provider| matches!(provider.config, StorageProvider::local(_)))
		.cloned()
		.collect();

	if providers.is_empty() {
		return Ok(false);
	}

	let task = self
		.services
		.server
		.runtime()
		.spawn_blocking(move || any_short_of_space(&providers, min_free_space));

	// on cancellation, drop a read still queued for the blocking pool
	let abort = task.abort_handle();

	defer! {{ abort.abort(); }}

	task.await.map_err(Into::into)
}

/// Whether any local provider's filesystem is short of space.
///
/// The first one found is logged with the space it has left. A filesystem that
/// cannot be read is passed over with a warning, so a check that never runs is
/// visible.
fn any_short_of_space<'a, I>(providers: I, min_free_space: u64) -> bool
where
	I: IntoIterator<Item = &'a Arc<Provider>>,
{
	providers
		.into_iter()
		.filter_map(|provider| extract_variant!(&provider.config, StorageProvider::local))
		.any(|local| {
			let path = &local.base_path;

			available_space(Path::new(path))
				.inspect_err(|error| {
					warn!(%path, %error, "Cannot read the space left for uploads.");
				})
				.ok()
				.filter(|&available| is_short_of_space(available, min_free_space))
				.inspect(|available| {
					warn!(
						%path, available, min_free_space,
						"Storage is short of space."
					);
				})
				.is_some()
		})
}

/// Whether this much available space is too little for new media.
///
/// Space exactly at the minimum is enough, so only less than it is short.
#[inline]
#[must_use]
pub(super) fn is_short_of_space(available: u64, min_free_space: u64) -> bool {
	available < min_free_space
}
