//! Defines thumbnail dimensions and scaling rules.
//!
//! A dimension carries the requested extent and resize method, then normalizes
//! them to the bounded variants stored by the media service.

use std::{
	cmp::{max, min},
	num::Saturating as Sat,
};

use ruma::{UInt, media::Method};
use tuwunel_core::{Result, checked, err, implement};

/// Dimension specification for a thumbnail.
///
/// Width and height describe the requested output extent. The method selects
/// proportional scaling or cropping to fill that extent.
#[derive(Debug, Eq, PartialEq)]
pub struct Dim {
	/// Requested output width in pixels.
	pub width: u32,

	/// Requested output height in pixels.
	pub height: u32,

	/// Resize operation applied to the source.
	pub method: Method,
}

/// Creates dimensions from Ruma integers.
///
/// Both values are checked before conversion, and an absent method uses the
/// endpoint's scaling default.
#[implement(Dim)]
pub fn from_ruma(width: UInt, height: UInt, method: Option<Method>) -> Result<Self> {
	let width = width
		.try_into()
		.map_err(|e| err!(Request(InvalidParam("Width is invalid: {e:?}"))))?;

	let height = height
		.try_into()
		.map_err(|e| err!(Request(InvalidParam("Height is invalid: {e:?}"))))?;

	Ok(Self::new(width, height, method))
}

/// Creates dimensions with an optional method.
///
/// An absent method selects proportional scaling.
#[implement(Dim)]
#[inline]
#[must_use]
pub fn new(width: u32, height: u32, method: Option<Method>) -> Self {
	Self {
		width,
		height,
		method: method.unwrap_or(Method::Scale),
	}
}

/// Scales dimensions to fit within a source.
///
/// The result preserves the source aspect ratio and never exceeds either the
/// requested extent or the source extent.
#[implement(Dim)]
pub fn scaled(&self, image: &Self) -> Result<Self> {
	let image_width = image.width;
	let image_height = image.height;

	let width = min(self.width, image_width);
	let height = min(self.height, image_height);

	let use_width = Sat(width) * Sat(image_height) < Sat(height) * Sat(image_width);

	let x = if use_width {
		let dividend = (Sat(height) * Sat(image_width)).0;
		checked!(dividend / image_height)?
	} else {
		width
	};

	let y = if !use_width {
		let dividend = (Sat(width) * Sat(image_height)).0;
		checked!(dividend / image_width)?
	} else {
		height
	};

	Ok(Self {
		width: x,
		height: y,
		method: Method::Scale,
	})
}

/// Returns whether generation cannot improve on the source.
///
/// A request passes through when it would upscale the source or when scaling
/// produces the source's own dimensions.
#[implement(Dim)]
pub fn is_passthrough(&self, source: &Self) -> Result<bool> {
	if self.width > source.width || self.height > source.height {
		return Ok(true);
	}

	let (width, height) = if self.crop() {
		(self.width, self.height)
	} else {
		let scaled = self.scaled(source)?;

		(scaled.width, scaled.height)
	};

	Ok(width == source.width && height == source.height)
}

/// The size a requested one is answered at.
///
/// Bucketing keeps the number of stored variants bounded. The two smallest
/// buckets hold square crops, and the others hold scaled pictures, from which
/// any other crop is cut on its way out. A request above every bucket answers
/// the sentinel, which stands for the original file.
#[implement(Dim)]
#[must_use]
pub fn normalized(&self) -> Self {
	let square = self.crop() && self.width == self.height;

	match (self.width, self.height) {
		| (0..=32, 0..=32) if square => Self::new(32, 32, Some(Method::Crop)),
		| (0..=96, 0..=96) if square => Self::new(96, 96, Some(Method::Crop)),
		| (0..=128, 0..=96) => Self::smallest_scaled(),
		| (0..=320, 0..=240) => Self::new(320, 240, Some(Method::Scale)),
		| (0..=640, 0..=480) => Self::new(640, 480, Some(Method::Scale)),
		| (0..=800, 0..=600) => Self::largest(),
		| _ => Self::default(),
	}
}

/// The smallest size a scaled thumbnail is generated at.
///
/// Its proportions are those of the larger sizes. A size of 96 by 96 would
/// share its key with the square crop.
#[implement(Dim)]
#[inline]
#[must_use]
fn smallest_scaled() -> Self { Self::new(128, 96, Some(Method::Scale)) }

/// The bucket this request was answered from before
/// [`Self::smallest_scaled`] was one.
///
/// Every small thumbnail was a square crop then, and those are still stored.
/// A request that any other bucket answers was answered from it all along.
#[implement(Dim)]
pub(in super::super) fn normalized_before(&self) -> Option<Self> {
	let side = max(self.width, self.height);

	self.normalized()
		.eq(&Self::smallest_scaled())
		.then(|| Self::new(side, side, Some(Method::Crop)).normalized())
}

/// Whether a crop at this size takes something off a picture of that size.
///
/// A picture that already has the proportions is left as it is, and so is one
/// smaller than the crop, since filling the crop would enlarge it.
#[implement(Dim)]
#[must_use]
pub fn cuts(&self, picture: &Self) -> bool {
	let has_area = self.width > 0 && self.height > 0;
	let fits = self.width <= picture.width && self.height <= picture.height;
	let has_proportions = u64::from(self.width).saturating_mul(picture.height.into())
		== u64::from(self.height).saturating_mul(picture.width.into());

	self.crop() && has_area && fits && !has_proportions
}

/// The largest size a thumbnail is generated at.
///
/// Every request above this normalizes to the sentinel instead, so it is
/// also the fallback for a picture whose own size cannot be read.
#[implement(Dim)]
#[inline]
#[must_use]
pub fn largest() -> Self { Self::new(800, 600, Some(Method::Scale)) }

/// The number of pixels a picture of this size holds.
///
/// Two sides of 32 bits each can multiply past 32 bits.
#[cfg(feature = "media_thumbnail")]
#[implement(Dim)]
#[inline]
#[must_use]
pub(super) fn pixels(&self) -> u64 { u64::from(self.width).saturating_mul(self.height.into()) }

/// Returns whether the method crops.
///
/// Scaling preserves the whole source, while cropping fills the requested
/// extent.
#[implement(Dim)]
#[inline]
#[must_use]
pub fn crop(&self) -> bool { self.method == Method::Crop }

/// Returns true for the sentinel that stands for the original file.
///
/// Every request too large to thumbnail normalizes to zero by zero, which
/// is also the key the original itself is stored under, so nothing may be
/// withheld there.
#[implement(Dim)]
#[inline]
#[must_use]
pub fn is_original(&self) -> bool { self.width == 0 && self.height == 0 }

impl Default for Dim {
	#[inline]
	fn default() -> Self {
		Self {
			width: 0,
			height: 0,
			method: Method::Scale,
		}
	}
}
