use axum::extract::State;
use ruma::{
	Mxc,
	api::{
		error::ErrorKind,
		federation::authenticated_media::{
			Content, ContentMetadata, FileOrLocation, get_content, get_content_thumbnail,
		},
	},
};
use tuwunel_core::{Error, Result, err, utils::content_disposition::make_content_disposition};
use tuwunel_service::media::{Animate, Dim, Media};

use crate::{ClientIp, RumaInline};

/// # `GET /_matrix/federation/v1/media/download/{mediaId}`
///
/// Load media from our server.
#[tracing::instrument(
	name = "media_get",
	level = "debug",
	skip_all,
	fields(%client)
)]
pub(crate) async fn get_content_route(
	State(services): State<crate::State>,
	ClientIp(client): ClientIp,
	body: RumaInline<get_content::v1::Request>,
) -> Result<get_content::v1::Response> {
	let mxc = Mxc {
		server_name: services.globals.server_name(),
		media_id: &body.media_id,
	};

	let Media {
		content,
		content_type,
		content_disposition,
	} = services
		.media
		.get(&mxc, Some(body.timeout_ms))
		.await
		.map_err(pending_as_absent)?;

	let content_disposition =
		make_content_disposition(content_disposition.as_ref(), content_type.as_deref(), None);

	let content = Content {
		file: content,
		content_type: content_type.map(Into::into),
		content_disposition: Some(content_disposition),
	};

	Ok(get_content::v1::Response {
		content: FileOrLocation::File(content),
		metadata: ContentMetadata::new(),
	})
}

/// Answers media that is not uploaded yet with a `404`, keeping its errcode.
///
/// The text asks for a `504`, which Synapse counts as this server being down,
/// and stops sending to it for ten minutes.
fn pending_as_absent(error: Error) -> Error {
	match error.kind() {
		| ErrorKind::NotYetUploaded =>
			err!(RequestStatus(NOT_FOUND, NotYetUploaded("Media has not been uploaded yet."))),
		| _ => error,
	}
}

/// # `GET /_matrix/federation/v1/media/thumbnail/{mediaId}`
///
/// Load media thumbnail from our server.
#[tracing::instrument(
	name = "media_thumbnail_get",
	level = "debug",
	skip_all,
	fields(%client)
)]
pub(crate) async fn get_content_thumbnail_route(
	State(services): State<crate::State>,
	ClientIp(client): ClientIp,
	body: RumaInline<get_content_thumbnail::v1::Request>,
) -> Result<get_content_thumbnail::v1::Response> {
	let dim = Dim::from_ruma(body.width, body.height, body.method.clone())?;
	let animate = Animate::from(body.animated);
	let mxc = Mxc {
		server_name: services.globals.server_name(),
		media_id: &body.media_id,
	};

	let Media {
		content,
		content_type,
		content_disposition,
	} = services
		.media
		.get_thumbnail(&mxc, &dim, animate, Some(body.timeout_ms))
		.await?;

	let content_disposition =
		make_content_disposition(content_disposition.as_ref(), content_type.as_deref(), None);

	let content = Content {
		file: content,
		content_type: content_type.map(Into::into),
		content_disposition: Some(content_disposition),
	};

	Ok(get_content_thumbnail::v1::Response {
		content: FileOrLocation::File(content),
		metadata: ContentMetadata::new(),
	})
}
