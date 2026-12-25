//! Turns a stored or fetched picture into the answer to one request.
//!
//! Thumbnails are stored at few sizes, and a crop of any other proportions is
//! cut from one of them on its way out. Cuts are never stored, so what they may
//! cost together is bounded here.

use ruma::media::Method;
use tuwunel_core::{
	Result, boxed, defer, implement, utils::content_disposition::content_type_class_is,
};

#[cfg(test)]
use super::tests::cut_control;
use super::{
	super::Media,
	Dim,
	generate::{decode_within, encode_png, header_dim, still, thumbnail_generate},
	request::unsupported,
	sniff::animates,
};

/// Cuts that may run at once.
///
/// Whoever can name a picture may ask for crops of it, other servers included,
/// and each request costs a cut.
pub(in super::super) const CUTS: usize = 4;

/// Pixels in the largest picture a cut decodes, eight times those of the
/// largest thumbnail.
///
/// A scaled thumbnail covers the size it is made at, so one of a very long
/// picture holds far more than that size does. A lower limit of the operator's
/// own holds for a cut as well.
const CUT_PIXELS: u64 = 8 * 800 * 600;

/// Refuses what is no picture, and cuts a picture to the proportions a crop
/// asks for.
///
/// Every thumbnail leaves through here, so a file that is no picture is
/// refused whether it was uploaded here, sent by a peer or stored by an
/// earlier version. A picture that needs no cut, does not decode or holds too
/// many pixels is handed back as it is. So is one that finds every cut taken,
/// since a request never waits for one.
#[implement(super::super::Service)]
#[boxed] // size firewall
#[tracing::instrument(name = "finish", level = "debug", skip(self, media))]
pub(super) async fn finish<'a>(&'a self, dim: &'a Dim, media: Media) -> Result<Media> {
	let max_pixels = self.services.config.media.thumbnail.max_pixels;
	let budget = CUT_PIXELS.min(max_pixels);
	let is_declared = declares_picture(&media);
	let needs_size = !is_declared || dim.crop();
	let size = needs_size
		.then(|| header_dim(&media.content))
		.flatten();

	if !is_declared && size.is_none() {
		return Err(unsupported());
	}

	if !size.is_some_and(|size| wants_cut(dim, &size, budget, &media.content)) {
		return Ok(media);
	}

	let Ok(permit) = self
		.thumbnail_cut_slots
		.clone()
		.try_acquire_owned()
	else {
		return Ok(media);
	};

	let dim = Dim::new(dim.width, dim.height, Some(Method::Crop));

	#[cfg(test)]
	let control = cut_control();

	let task = self
		.services
		.server
		.runtime()
		.spawn_blocking(move || {
			let _permit = permit;

			#[cfg(test)]
			if let Some(control) = control.as_ref() {
				control.hold();
			}

			cut(&media.content, &dim, budget)
				.map(still)
				.unwrap_or(media)
		});

	// on cancellation, drop a cut still queued for the blocking pool
	let abort = task.abort_handle();

	defer! {{ abort.abort(); }}

	task.await.map_err(Into::into)
}

/// Whether the type this media was declared under names a picture.
///
/// That is enough for it to be served, since a client may show a format this
/// server cannot read.
fn declares_picture(media: &Media) -> bool {
	media
		.content_type
		.as_deref()
		.is_some_and(|content_type| content_type_class_is(content_type, "image"))
}

/// Whether a request is owed a cut of this picture, and one within bounds.
///
/// An animation keeps its shape, since cutting it would encode every frame
/// anew for each request.
fn wants_cut(dim: &Dim, size: &Dim, budget: u64, picture: &[u8]) -> bool {
	dim.cuts(size)
		&& size.pixels() <= budget
		&& !dim.normalized().is_original()
		&& !animates(picture)
}

/// Encodes the middle of a picture as a PNG of exactly this size.
///
/// A picture past the budget is an error, like one that does not decode.
pub(super) fn cut(picture: &[u8], dim: &Dim, budget: u64) -> Result<Vec<u8>> {
	decode_within(picture, budget)
		.and_then(|picture| thumbnail_generate(&picture, dim))
		.and_then(encode_png)
}
