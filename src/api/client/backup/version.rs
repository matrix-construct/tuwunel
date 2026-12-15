use axum::extract::State;
use ruma::api::client::backup::{
	create_backup_version::{self, v3::Response as CreateResponse},
	get_latest_backup_info::{self, v3::Response as GetLatestResponse},
};
use tuwunel_core::{Result, err};

use super::{get_count_etag, validate_algorithm_shape};
use crate::{Ruma, RumaInline};

/// # `POST /_matrix/client/r0/room_keys/version`
///
/// Creates a new backup.
pub(crate) async fn create_backup_version_route(
	State(services): State<crate::State>,
	body: Ruma<create_backup_version::v3::Request>,
) -> Result<create_backup_version::v3::Response> {
	validate_algorithm_shape(&body.algorithm)
		.map_err(|e| err!(Request(BadJson("Invalid backup metadata: {e}"))))?;

	let version = services
		.key_backups
		.create_backup(body.sender_user(), &body.algorithm)
		.await?;

	Ok(CreateResponse { version })
}

/// # `GET /_matrix/client/r0/room_keys/version`
///
/// Get information about the latest backup version.
pub(crate) async fn get_latest_backup_info_route(
	State(services): State<crate::State>,
	body: RumaInline<get_latest_backup_info::v3::Request>,
) -> Result<get_latest_backup_info::v3::Response> {
	let (version, algorithm) = services
		.key_backups
		.get_latest_backup(body.sender_user())
		.await
		.map_err(|e| {
			if e.is_missing() {
				err!(Request(NotFound("Key backup does not exist.")))
			} else {
				e
			}
		})?;

	validate_algorithm_shape(&algorithm)
		.map_err(|e| err!(Request(NotFound("Key backup does not exist: {e}"))))?;

	let (count, etag) = get_count_etag(&services, body.sender_user(), &version).await?;

	Ok(GetLatestResponse { algorithm, count, etag, version })
}
