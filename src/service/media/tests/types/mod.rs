//! The type an original is stored and served under.
//!
//! It is the one its uploader declared, whatever the bytes are. A thumbnail
//! goes by the bytes, and so does a request that forbids animation.

use ruma::Mxc;
use tuwunel_core::{Result, config::Figment};

use super::{super::may_redirect, scale};
use crate::{
	Services,
	media::{Animate, Dim, Media},
	test_utils::fixture,
};

/// A one-by-one GIF carrying two frames.
///
/// The second frame is what makes its container name an animation.
const ANIMATION: &[u8] = &[
	0x47, 0x49, 0x46, 0x38, 0x39, 0x61, 0x01, 0x00, 0x01, 0x00, 0x80, 0x00, 0x00, 0x00, 0x00,
	0x00, 0xFF, 0xFF, 0xFF, 0x21, 0xF9, 0x04, 0x01, 0x00, 0x00, 0x00, 0x00, 0x2C, 0x00, 0x00,
	0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x02, 0x01, 0x44, 0x00, 0x21, 0xF9, 0x04, 0x01,
	0x00, 0x00, 0x00, 0x00, 0x2C, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x02,
	0x01, 0x44, 0x00, 0x3B,
];

#[tokio::test]
async fn an_empty_type_is_no_type() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	for declared in [None, Some("")] {
		let mxc = mxc(services, declared.map_or("untyped", |_| "empty"));

		services
			.media
			.create(&mxc, None, None, declared, b"media")
			.await?;

		let stored = services.media.get_stored(&mxc).await?;

		assert_eq!(stored.content_type, None, "{declared:?}");
	}

	Ok(())
}

fn mxc<'a>(services: &'a Services, media_id: &'a str) -> Mxc<'a> {
	Mxc {
		server_name: services.globals.server_name(),
		media_id,
	}
}

/// A download is owed the uploaded type, and a thumbnail its container's.
///
/// The animation is declared a PNG, so the two answers differ.
#[tokio::test]
async fn an_animation_downloads_as_it_was_uploaded() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let mxc = mxc(services, "animation");

	services
		.media
		.create(&mxc, None, None, Some("image/png"), ANIMATION)
		.await?;

	let original = services.media.get_stored(&mxc).await?;

	assert_eq!(original.content, ANIMATION);
	assert_eq!(original.content_type.as_deref(), Some("image/png"));

	let Media { content, content_type, .. } = services
		.media
		.get_stored_thumbnail(&mxc, &scale(1024, 768), Animate::Allowed)
		.await?;

	assert_eq!(content, ANIMATION);
	assert_eq!(content_type.as_deref(), Some("image/gif"));

	Ok(())
}

/// Only a request that accepts animation may be sent to an original.
///
/// The original's type is its uploader's word, where a thumbnail's names its
/// container.
#[test]
fn a_redirect_trusts_no_declared_type() {
	let original = Dim::default();
	let thumbnail = scale(320, 240);

	for (dim, animate, content_type, redirects) in [
		(&original, Animate::Allowed, "image/gif", true),
		(&original, Animate::Allowed, "image/png", true),
		(&original, Animate::Never, "image/gif", false),
		(&original, Animate::Never, "image/png", false),
		(&thumbnail, Animate::Allowed, "image/gif", true),
		(&thumbnail, Animate::Never, "image/gif", false),
		(&thumbnail, Animate::Never, "image/png", true),
	] {
		assert_eq!(
			may_redirect(dim, animate, Some(content_type)),
			redirects,
			"{dim:?} {animate:?} {content_type}"
		);
	}
}
