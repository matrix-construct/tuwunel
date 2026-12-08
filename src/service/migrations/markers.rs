//! Typed migration markers and the column that holds them.
//!
//! A namespaced marker is a row of `stepid_marker`: its key is the step's name
//! as raw UTF-8, the same bytes as the step's loose `global` key, and its value
//! is one class byte followed by the step's own payload. The one-byte value
//! `[1]` at the `global` key `marker_layout` selects this layout; without that
//! key the loose `global` keys are authoritative. A build that knows a marker
//! ignores its stored class; the class tells a build that does not know it how
//! to treat the database.

use std::fmt;

#[cfg(test)]
mod tests;

/// How a build that does not know a marker treats the database carrying it.
///
/// A build that knows the marker ignores its stored class.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Class {
	/// An unknown marker of this class lets every boot proceed.
	///
	/// When `reap` is set, a writable boot deletes the marker, so the release
	/// that wrote it runs its step again.
	Compatible {
		reap: bool,
	},

	/// A read-only or secondary open proceeds; a writable boot refuses.
	ReadOnly,

	/// Every boot refuses.
	Incompatible,
}

/// The class of a marker any older build may ignore and leave in place.
///
/// A writable boot keeps the stamp, so returning to the release that wrote it
/// does not run the step again on account of the downgrade.
pub(crate) const COMPATIBLE: Class = Class::Compatible { reap: false };

/// A migration step's name and how a build that does not know it treats it.
///
/// The class is fixed when the marker is first stamped; a change of meaning
/// takes a new name.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Marker {
	pub(crate) name: &'static str,
	pub(crate) class: Class,
}

impl Marker {
	#[must_use]
	pub(crate) const fn new(name: &'static str, class: Class) -> Self { Self { name, class } }
}

impl fmt::Display for Marker {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str(self.name) }
}

impl From<Class> for u8 {
	fn from(class: Class) -> Self {
		match class {
			| Class::Compatible { reap: false } => 1,
			| Class::Compatible { reap: true } => 2,
			| Class::ReadOnly => 3,
			| Class::Incompatible => 4,
		}
	}
}

impl TryFrom<u8> for Class {
	type Error = u8;

	fn try_from(code: u8) -> Result<Self, Self::Error> {
		match code {
			| 1 => Ok(COMPATIBLE),
			| 2 => Ok(Self::Compatible { reap: true }),
			| 3 => Ok(Self::ReadOnly),
			| 4 => Ok(Self::Incompatible),
			| unknown => Err(unknown),
		}
	}
}
