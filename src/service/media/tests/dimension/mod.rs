//! Which stored size answers a request, and when a crop is cut from it.
//!
//! Only the two smallest sizes hold crops, and square ones. Before there was a
//! small scaled size, they answered every small request.

use super::{super::Dim, crop, scale, source};

#[test]
fn each_request_has_its_bucket() {
	for (asked, bucket) in [
		(crop(16, 16), crop(32, 32)),
		(crop(32, 32), crop(32, 32)),
		(crop(33, 33), crop(96, 96)),
		(crop(96, 96), crop(96, 96)),
		(crop(0, 0), crop(32, 32)),
		(scale(16, 16), scale(128, 96)),
		(scale(96, 96), scale(128, 96)),
		(scale(128, 96), scale(128, 96)),
		(scale(0, 0), scale(128, 96)),
		(crop(96, 48), scale(128, 96)),
		(crop(96, 0), scale(128, 96)),
		(scale(96, 0), scale(128, 96)),
		(crop(97, 97), scale(320, 240)),
		(scale(129, 96), scale(320, 240)),
		(crop(320, 240), scale(320, 240)),
		(crop(321, 240), scale(640, 480)),
		(scale(640, 480), scale(640, 480)),
		(crop(641, 480), scale(800, 600)),
		(scale(800, 600), scale(800, 600)),
		(crop(801, 600), Dim::default()),
		(scale(800, 601), Dim::default()),
	] {
		assert_eq!(asked.normalized(), bucket, "{asked:?}");
	}
}

#[test]
fn a_small_request_had_another_bucket() {
	for (asked, before) in [
		(scale(32, 32), Some(crop(32, 32))),
		(crop(32, 16), Some(crop(32, 32))),
		(scale(33, 8), Some(crop(96, 96))),
		(scale(96, 96), Some(crop(96, 96))),
		(scale(100, 90), Some(scale(320, 240))),
		(crop(32, 32), None),
		(crop(96, 96), None),
		(scale(320, 240), None),
		(scale(1024, 768), None),
	] {
		assert_eq!(asked.normalized_before(), before, "{asked:?}");
	}
}

#[test]
fn a_crop_cuts_only_what_it_fits_in_and_differs_from() {
	for (asked, picture, cuts) in [
		(crop(200, 200), source(480, 240), true),
		(crop(480, 200), source(480, 240), true),
		(crop(100, 240), source(480, 240), true),
		(crop(200, 100), source(480, 240), false),
		(crop(480, 240), source(480, 240), false),
		(crop(240, 241), source(480, 240), false),
		(crop(481, 100), source(480, 240), false),
		(crop(0, 200), source(480, 240), false),
		(crop(200, 0), source(480, 240), false),
		(scale(200, 200), source(480, 240), false),
	] {
		assert_eq!(asked.cuts(&picture), cuts, "{asked:?} of {picture:?}");
	}
}
