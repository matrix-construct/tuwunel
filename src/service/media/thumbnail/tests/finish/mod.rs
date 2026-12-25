//! What a thumbnail request is answered with once its picture is in hand.
//!
//! A stored size answers most requests as it is. A crop of other proportions is
//! cut from one and not stored.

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
use ruma::{Mxc, media::Method};
use tokio::time::timeout;
use tuwunel_core::{Error, Result, config::Figment};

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
