//! Handles media thumbnail requests.
//!
//! Request routing, source admission, dimensions, still generation, animation
//! policy, and animated encoding live in focused units below.

mod animate;
mod dimension;
#[cfg(feature = "media_thumbnail")]
mod encode;
#[cfg(feature = "media_thumbnail")]
mod finish;
#[cfg(feature = "media_thumbnail")]
mod generate;
mod request;
mod sniff;
#[cfg(all(test, feature = "media_thumbnail"))]
mod tests;

#[cfg(test)]
pub(super) use animate::ANIMATED_TYPES;
pub use animate::Animate;
pub use dimension::Dim;
#[cfg(all(test, feature = "media_thumbnail"))]
pub(super) use encode::encode_frames;
#[cfg(feature = "media_thumbnail")]
pub(super) use finish::CUTS;
#[cfg(feature = "media_thumbnail")]
pub(super) use generate::is_too_large;
#[cfg(all(test, feature = "media_thumbnail"))]
pub(super) use generate::thumbnail_generate;
pub(super) use request::unsupported;
#[cfg(test)]
pub(super) use sniff::animated_type;
pub(super) use sniff::{animates, sequence};
