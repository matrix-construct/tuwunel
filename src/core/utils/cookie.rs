//! HTTP cookie construction.
//!
//! Holds the `Set-Cookie` values that more than one API surface builds, so each
//! attribute is decided in one place.

use axum_extra::extract::cookie::Cookie;

/// A cookie that deletes the browser's `name` cookie set at `path`.
///
/// A deletion replaces the stored cookie only when its name, domain and path
/// all match (RFC 6265 section 5.3), so `path` must be the one the cookie was
/// set with. It is marked `Secure`, which suits a cookie set `Secure` over
/// https, as every cookie the server sets is.
#[must_use]
pub fn removal<'a>(name: &'a str, path: &'a str) -> Cookie<'a> {
	Cookie::build((name, ""))
		.path(path)
		.secure(true)
		.removal()
		.build()
}
