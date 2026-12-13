//! Assertions that return an error instead of panicking.
//!
//! A test running many cases collects each case's error, so one failing case
//! leaves the rest to run and report. Only a binary declaring it by path
//! compiles it, so the boot fixture's other binaries stay free of its dead
//! code.

use std::fmt::Debug;

use tuwunel_core::{Result, err, utils::BoolExt};

/// Fails unless what was `found` is what was `wanted`, naming the comparison.
///
/// The error carries both values, so a failed case reads without its log.
pub(crate) fn expect_eq<T: Debug + PartialEq>(what: &str, found: T, wanted: T) -> Result {
	let equal = found == wanted;

	BoolExt::ok_or_else(equal, move || err!("{what}: found {found:?}, wanted {wanted:?}"))
}
