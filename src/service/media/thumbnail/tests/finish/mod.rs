//! What a thumbnail request is answered with once its picture is in hand.
//!
//! A stored size answers most requests as it is. A crop of other proportions is
//! cut from one and not stored, and a file that is no picture is refused.

use std::{
	io::Cursor,
	iter::repeat_with,
	sync::{Arc, atomic::Ordering::SeqCst},
	time::Duration,
};

use futures::{StreamExt, TryStreamExt, stream::FuturesUnordered};
use image::{
	DynamicImage, Frame, GrayImage, ImageFormat, ImageReader, Luma, Rgb, RgbImage, RgbaImage,
	codecs::gif::GifEncoder, load_from_memory,
};
use ruma::{Mxc, api::error::ErrorKind, media::Method, server_name};
use tokio::time::timeout;
use tuwunel_core::{Error, Result, config::Figment, http::StatusCode};

use super::{
	super::{
		super::{Media, data::key_mxc},
		Animate, Dim,
		finish::{CUTS, cut},
	},
	CUT_CONTROL, CutControl, OpenOnDrop,
};
use crate::{
	Services,
	test_utils::{fixture, phased_fixture},
};

const WIDE: (u32, u32) = (1000, 500);

const PNG: &str = "image/png";

// The stand-in for a video program gives this frame, 1000 by 800 pixels.
#[cfg(unix)]
const FRAME: &str =
	concat!(env!("CARGO_MANIFEST_DIR"), "/../main/tests/media/fixtures/still_1000x800.png");

const SVG: &[u8] = b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>";

/// Each method is honoured at every size, and only the buckets are stored.
///
/// The picture is twice as wide as high and larger than every bucket, so a crop
/// and a scaled answer always differ in shape.
#[tokio::test]
async fn a_method_is_honoured_at_every_size() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let wide = blank(WIDE);

	store(services, "wide", PNG, &wide).await?;

	for (asked, answer) in [
		(scale(96, 96), (192, 96)),
		(crop(96, 96), (96, 96)),
		(crop(96, 48), (192, 96)),
		(crop(48, 96), (48, 96)),
		(scale(200, 200), (480, 240)),
		(crop(200, 200), (200, 200)),
		(crop(200, 150), (200, 150)),
		(crop(1600, 900), WIDE),
	] {
		let media = thumbnail(services, "wide", &asked).await?;

		assert_eq!(dimensions(&media.content), answer, "{asked:?}");
	}

	let stored = services
		.media
		.db
		.search_mxc_metadata_prefix(&mxc(services, "wide"))
		.await?;

	let sizes: Vec<_> = stored.iter().map(|key| size(key)).collect();

	assert_eq!(sizes, [(0, 0), (96, 96), (128, 96), (320, 240)]);

	Ok(())
}

#[test]
fn a_cut_keeps_the_middle() {
	let bands = RgbImage::from_fn(300, 100, |x, _| match x / 100 {
		| 0 => Rgb([255, 0, 0]),
		| 1 => Rgb([0, 255, 0]),
		| _ => Rgb([0, 0, 255]),
	});

	let middle = cut(&png(bands), &crop(100, 100), u64::MAX).expect("cuts");
	let middle = load_from_memory(&middle)
		.expect("the cut decodes")
		.into_rgb8();

	assert_eq!(middle.dimensions(), (100, 100));
	assert!(
		middle
			.pixels()
			.all(|pixel| *pixel == Rgb([0, 255, 0]))
	);
}

/// At most `CUTS` cuts run at once, and a request past them is answered uncut.
///
/// Every cut is held until the requests that got none are answered, so a cut
/// that gave its place up early would let another start.
#[tokio::test]
async fn cuts_past_the_limit_are_not_made() -> Result {
	let config = Figment::new().merge(("media.thumbnail.animated", false));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let asked = crop(200, 200);
	let control = Arc::new(CutControl::default());
	let _open = OpenOnDrop(Arc::clone(&control.gate));

	store(services, "busy", PNG, &blank(WIDE)).await?;

	let exercise = async {
		let mut requests: FuturesUnordered<_> =
			repeat_with(|| thumbnail(services, "busy", &asked))
				.take(CUTS.saturating_mul(2))
				.collect();

		let uncut: Vec<_> = requests.by_ref().take(CUTS).try_collect().await?;

		control.gate.open();

		let cut: Vec<_> = requests.try_collect().await?;

		Ok::<_, Error>((uncut, cut))
	};

	let (uncut, cut) =
		timeout(Duration::from_secs(30), CUT_CONTROL.scope(Arc::clone(&control), exercise))
			.await
			.expect("requests past the limit do not wait")?;

	assert_eq!(control.started.load(SeqCst), CUTS);

	let sizes = |answers: Vec<Media>| {
		answers
			.iter()
			.map(|media| dimensions(&media.content))
			.collect::<Vec<_>>()
	};

	assert_eq!(sizes(uncut), [(480, 240); CUTS]);
	assert_eq!(sizes(cut), [(200, 200); CUTS]);

	Ok(())
}

/// The operator's limit holds for a cut of a thumbnail another server made.
///
/// A picture of exactly as many pixels is cut, and one pixel fewer allowed
/// leaves it as the server sent it.
#[tokio::test]
async fn a_cut_keeps_to_the_configured_limit() -> Result {
	const PEERS: (u32, u32) = (480, 240);
	const CASES: [(u32, (u32, u32)); 2] = [(480 * 240, (200, 200)), (480 * 240 - 1, PEERS)];

	let config =
		|phase: usize| Figment::new().merge(("media.thumbnail.max_pixels", CASES[phase].0));

	let Some((phase, fixture)) = phased_fixture(CASES.len(), config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let stored = blank(PEERS);

	services
		.media
		.upload_thumbnail(&mxc(services, "peer"), None, Some(PNG), &scale(320, 240), &stored)
		.await?;

	let media = thumbnail(services, "peer", &crop(200, 200)).await?;

	assert_eq!(dimensions(&media.content), CASES[phase].1);

	Ok(())
}

/// A picture too long to be decoded for each request comes back uncut.
///
/// Both pictures are too low to fill their bucket, so each is served in place of
/// its own thumbnail.
#[tokio::test]
async fn a_very_long_picture_is_not_cut() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let asked = crop(99, 99);

	for (media_id, length, answer) in
		[("long", 38_000, (99, 99)), ("longer", 39_000, (39_000, 100))]
	{
		let picture = png(GrayImage::from_pixel(length, 100, Luma([128])));

		store(services, media_id, PNG, &picture).await?;

		let media = thumbnail(services, media_id, &asked).await?;

		assert_eq!(dimensions(&media.content), answer, "{media_id}");
	}

	Ok(())
}

#[tokio::test]
async fn what_cannot_be_cut_is_served_whole() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let animation = animation();
	let whole = blank(WIDE);
	let truncated = &whole[..whole.len() / 2];

	store(services, "animation", "image/gif", &animation).await?;
	store(services, "truncated", PNG, truncated).await?;

	let moving = services
		.media
		.get_stored_thumbnail(&mxc(services, "animation"), &crop(200, 200), Animate::Allowed)
		.await?;

	let broken = thumbnail(services, "truncated", &crop(200, 200)).await?;

	assert_eq!(moving.content_type.as_deref(), Some("image/gif"));
	assert_eq!(dimensions(&moving.content), (480, 240));
	assert_eq!(broken.content, truncated);

	Ok(())
}

/// A file that is no picture has no thumbnail, at any size.
///
/// A type naming a picture is taken at its word, since a client may show a
/// format this server cannot read, and a readable picture needs no such type.
#[tokio::test]
async fn only_a_picture_has_a_thumbnail() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let wide = blank(WIDE);
	let truncated = &wide[..60];

	store(services, "text", "text/plain", b"text").await?;
	store(services, "video", "video/mp4", b"video").await?;
	store(services, "unknown", "application/octet-stream", b"\x00\x01").await?;
	store(services, "svg", "image/svg+xml", SVG).await?;
	store(services, "truncated", PNG, truncated).await?;
	store(services, "mistyped", "text/plain", &wide).await?;

	services
		.media
		.upload_thumbnail(&mxc(services, "row"), None, Some("text/plain"), &crop(96, 96), b"text")
		.await?;

	for asked in [crop(96, 96), scale(1600, 1200)] {
		for media_id in ["text", "video", "unknown"] {
			unsupported(services, media_id, &asked).await;
		}

		for (media_id, content) in [("svg", SVG), ("truncated", truncated)] {
			let media = thumbnail(services, media_id, &asked).await?;

			assert_eq!(media.content, content, "{media_id} {asked:?}");
		}
	}

	unsupported(services, "row", &crop(96, 96)).await;

	let small = thumbnail(services, "mistyped", &crop(96, 96)).await?;
	let original = thumbnail(services, "mistyped", &scale(1600, 1200)).await?;

	assert_eq!(dimensions(&small.content), (96, 96));
	assert_eq!(original.content, wide);

	Ok(())
}

async fn unsupported(services: &Services, media_id: &str, dim: &Dim) {
	let mxc = mxc(services, media_id);

	refused(services, &mxc, dim, StatusCode::BAD_REQUEST, ErrorKind::Unknown).await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_video_is_answered_with_its_frame() -> Result {
	let config = Figment::new().merge(("media.video_thumbnail.command", ["cat", FRAME]));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	store(services, "clip", "video/mp4", b"video").await?;

	let media = thumbnail(services, "clip", &scale(1600, 1200)).await?;

	assert_eq!(media.content_type.as_deref(), Some(PNG));
	assert_eq!(dimensions(&media.content), (800, 640));

	Ok(())
}

/// The first request runs the program, and the others are refused from memory.
///
/// All of them hear that the frame is too large, not that there is none.
#[cfg(unix)]
#[tokio::test]
async fn a_videos_oversized_frame_is_too_large_each_time() -> Result {
	let config = Figment::new()
		.merge(("media.video_thumbnail.command", ["cat", FRAME]))
		.merge(("media.thumbnail.max_pixels", 700_000));

	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let clip = mxc(services, "clip");
	let status = StatusCode::PAYLOAD_TOO_LARGE;

	store(services, "clip", "video/mp4", b"video").await?;

	for asked in [scale(320, 240), scale(320, 240), scale(1600, 1200)] {
		refused(services, &clip, &asked, status, ErrorKind::TooLarge).await;
	}

	Ok(())
}

#[tokio::test]
async fn a_broken_animation_has_no_still() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let header = b"GIF89a\x01\x00\x01\x00\x00\x00\x00";
	let frame = b"\x2C\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x00";
	let animation = [header.as_slice(), frame, frame, b"\x3B"].concat();

	store(services, "broken", "image/gif", &animation).await?;

	for asked in [scale(96, 96), scale(1600, 1200)] {
		unsupported(services, "broken", &asked).await;
	}

	Ok(())
}

async fn refused(
	services: &Services,
	mxc: &Mxc<'_>,
	dim: &Dim,
	status: StatusCode,
	kind: ErrorKind,
) {
	let error = services
		.media
		.get_thumbnail(mxc, dim, Animate::Never, None)
		.await
		.expect_err("no thumbnail is made");

	assert_eq!((error.status_code(), error.kind()), (status, kind), "{mxc} {dim:?}: {error}");
}

/// A picture past the pixel limit is refused as too large, not served whole.
///
/// Another server's picture is that server's fault. A request past every size
/// is owed the original, which is no thumbnail.
#[tokio::test]
async fn a_picture_past_the_limit_is_too_large() -> Result {
	let config = Figment::new().merge(("media.thumbnail.max_pixels", 400_000));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let wide = blank(WIDE);
	let remote = Mxc {
		server_name: server_name!("remote.test"),
		media_id: "wide",
	};

	store(services, "wide", PNG, &wide).await?;

	services
		.media
		.create(&remote, None, None, Some(PNG), &wide)
		.await?;

	let local = mxc(services, "wide");
	let (ours, theirs) = (StatusCode::PAYLOAD_TOO_LARGE, StatusCode::BAD_GATEWAY);

	for asked in [crop(96, 96), scale(320, 240)] {
		refused(services, &local, &asked, ours, ErrorKind::TooLarge).await;
		refused(services, &remote, &asked, theirs, ErrorKind::TooLarge).await;
	}

	let original = thumbnail(services, "wide", &scale(1600, 1200)).await?;

	assert_eq!(original.content, wide);

	Ok(())
}

fn blank((width, height): (u32, u32)) -> Vec<u8> { png(RgbImage::new(width, height)) }

fn png<Picture>(picture: Picture) -> Vec<u8>
where
	Picture: Into<DynamicImage>,
{
	let mut content = Cursor::new(Vec::new());

	picture
		.into()
		.write_to(&mut content, ImageFormat::Png)
		.expect("test picture encodes");

	content.into_inner()
}

fn animation() -> Vec<u8> {
	let frame = || Frame::new(RgbaImage::new(WIDE.0, WIDE.1));
	let mut content = Vec::new();

	GifEncoder::new(&mut content)
		.encode_frames([frame(), frame()])
		.expect("test animation encodes");

	content
}

fn dimensions(picture: &[u8]) -> (u32, u32) {
	ImageReader::new(Cursor::new(picture))
		.with_guessed_format()
		.expect("reads from memory")
		.into_dimensions()
		.expect("the header reads")
}

// A row's key holds its size as two big-endian integers after the URI.
fn size(key: &[u8]) -> (u32, u32) {
	let start = key_mxc(key).len().saturating_add(1);
	let word = |at: usize| {
		key.get(at..at.saturating_add(4))
			.and_then(|bytes| bytes.try_into().ok())
			.map(u32::from_be_bytes)
			.expect("the key holds a size")
	};

	(word(start), word(start.saturating_add(4)))
}

async fn thumbnail(services: &Services, media_id: &str, dim: &Dim) -> Result<Media> {
	services
		.media
		.get_stored_thumbnail(&mxc(services, media_id), dim, Animate::Never)
		.await
}

async fn store(
	services: &Services,
	media_id: &str,
	content_type: &str,
	content: &[u8],
) -> Result {
	services
		.media
		.create(&mxc(services, media_id), None, None, Some(content_type), content)
		.await
		.map(drop)
}

fn mxc<'a>(services: &'a Services, media_id: &'a str) -> Mxc<'a> {
	Mxc {
		server_name: services.globals.server_name(),
		media_id,
	}
}

fn scale(width: u32, height: u32) -> Dim { Dim::new(width, height, None) }

fn crop(width: u32, height: u32) -> Dim { Dim::new(width, height, Some(Method::Crop)) }
