//! Thumbnails a peer sends, refuses or can no longer be asked for.
//!
//! The peer is asked at the stored sizes alone, and what it sends is checked
//! and cut on the way to the client like a picture stored here.

use std::{io::Cursor, sync::LazyLock, time::Duration};

use axum::{
	http::StatusCode,
	response::{IntoResponse, Response},
};
use image::{ImageFormat, ImageReader, RgbImage};
use tuwunel_core::{
	Err, Error, Result, err,
	ruma::{Mxc, ServerName, api::error::ErrorKind, media::Method},
};
use tuwunel_service::{
	Services,
	media::{Animate, Dim, Media},
};

use super::{answered, asked, asked_with, fixture_user, multipart};

const WIDE: &str = "peerthumbnail0wide";

const GONE: &str = "peerthumbnail0gone";

const TIMEOUT: Duration = Duration::from_secs(10);

static PICTURE: LazyLock<Vec<u8>> = LazyLock::new(|| png(480, 240));

/// The peer's answer for media that is this module's, or none for any other.
pub(super) fn answer(path: &str) -> Option<Response> {
	let (_, media_id) = path.rsplit_once('/')?;

	match media_id {
		| WIDE => Some(multipart("image/png", &PICTURE)),
		| GONE => Some((StatusCode::BAD_GATEWAY, "gone").into_response()),
		| _ => None,
	}
}

#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn exercise(services: &Services, peer: &ServerName) -> Result {
	a_crop_is_cut_from_a_scaled_answer(services, peer).await?;
	a_gone_peers_old_crop_still_answers(services, peer).await
}

/// A peer may keep small crops only, so it is never asked for a large one.
///
/// The wide picture it sends is cut here, for the first request and again for
/// the next, which reads the stored one.
#[tracing::instrument(level = "debug", skip_all)]
async fn a_crop_is_cut_from_a_scaled_answer(services: &Services, peer: &ServerName) -> Result {
	let before = answered();

	twice(services, peer, WIDE, (200, 200, Method::Crop), (200, 200)).await?;

	asked_once(before)?;
	asked_with(320, 240, "scale")
}

/// Expects a thumbnail of these dimensions from two requests in a row.
///
/// The first answer comes from the peer and the next from storage.
#[tracing::instrument(level = "debug", skip_all)]
async fn twice(
	services: &Services,
	peer: &ServerName,
	media_id: &str,
	size: (u32, u32, Method),
	expected: (u32, u32),
) -> Result {
	for _ in 0..2 {
		let media = thumbnail(services, peer, media_id, size.clone()).await?;

		has_size(&media, expected)?;
	}

	Ok(())
}

/// Small scaled requests were once stored as a square crop.
///
/// It answers them for as long as the peer cannot be asked again, and no
/// request it is too small for.
#[tracing::instrument(level = "debug", skip_all)]
async fn a_gone_peers_old_crop_still_answers(services: &Services, peer: &ServerName) -> Result {
	let mxc = Mxc { server_name: peer, media_id: GONE };
	let old = Dim::new(96, 96, Some(Method::Crop));

	services
		.media
		.upload_thumbnail(&mxc, None, Some("image/png"), &old, &png(96, 96))
		.await?;

	let media = thumbnail(services, peer, GONE, (96, 96, Method::Scale)).await?;

	has_size(&media, (96, 96))?;

	let error = refusal(services, peer, GONE, (320, 240, Method::Scale)).await?;

	is_refused_as(&error, StatusCode::NOT_FOUND, &ErrorKind::NotFound)
}

async fn refusal(
	services: &Services,
	peer: &ServerName,
	media_id: &str,
	size: (u32, u32, Method),
) -> Result<Error> {
	thumbnail(services, peer, media_id, size)
		.await
		.err()
		.ok_or_else(|| err!("{media_id} has a thumbnail"))
}

#[tracing::instrument(level = "debug", skip_all)]
async fn thumbnail(
	services: &Services,
	peer: &ServerName,
	media_id: &str,
	(width, height, method): (u32, u32, Method),
) -> Result<Media> {
	let mxc = Mxc { server_name: peer, media_id };
	let dim = Dim::new(width, height, Some(method));
	let user = fixture_user(services)?;

	services
		.media
		.get_or_fetch_thumbnail(&mxc, &dim, Animate::Never, TIMEOUT, &user)
		.await
}

fn has_size(media: &Media, expected: (u32, u32)) -> Result {
	let size = ImageReader::new(Cursor::new(&media.content))
		.with_guessed_format()?
		.into_dimensions()
		.map_err(|error| err!("the answer is no picture: {error}"))?;

	match size == expected {
		| true => Ok(()),
		| false => Err!("the answer is {size:?}, expected {expected:?}"),
	}
}

fn asked_once(before: usize) -> Result {
	match asked(before) {
		| 1 => Ok(()),
		| times => Err!("the peer was asked {times} times, expected 1"),
	}
}

fn is_refused_as(error: &Error, status: StatusCode, kind: &ErrorKind) -> Result {
	match (error.status_code(), &error.kind()) == (status, kind) {
		| true => Ok(()),
		| false => Err!("refused with {error}, expected {status} {kind}"),
	}
}

fn png(width: u32, height: u32) -> Vec<u8> {
	let mut content = Cursor::new(Vec::new());

	RgbImage::new(width, height)
		.write_to(&mut content, ImageFormat::Png)
		.expect("test picture encodes");

	content.into_inner()
}
