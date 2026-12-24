//! Hostname and URL matching utilities.
//!
//! These helpers provide reusable matching rules that the URL parser does not
//! expose directly.

use std::{
	borrow::Cow,
	fmt::{self, Display, Write},
	net::Ipv4Addr,
};

use http::Uri;
use url::{Host, Url, form_urlencoded::Serializer};

use super::string::is_unreserved_byte;

/// Percent-encodes a string for use in a URL component.
///
/// ASCII letters, digits and unreserved punctuation remain unchanged.
/// Other UTF-8 bytes are encoded with uppercase hexadecimal digits.
#[must_use]
pub fn url_encode(s: &str) -> String {
	s.bytes()
		.fold(String::with_capacity(s.len()), |mut out, b| {
			if is_unreserved_byte(b) {
				out.push(b.into());
			} else {
				write!(&mut out, "%{b:02X}").ok();
			}

			out
		})
}

/// Whether a URL is an absolute `https://` one with a host, as written.
///
/// Parsing alone also accepts a slashless `https:host`, which a browser
/// resolves against the page it is on.
#[must_use]
pub fn is_https_url(value: &str) -> bool {
	let has_https_prefix = value
		.split_once("://")
		.is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("https"));

	has_https_prefix && Url::parse(value).is_ok_and(|url| url.has_host())
}

/// Whether a redirect URI is named by an entry in `allowed`.
///
/// An `https` URI is named by its host, as is an `http` one to a loopback host;
/// any other `http` URI is never named. A URI of any other scheme is named by
/// its scheme, such as the RFC 8252 §7.1 private-use
/// `io.element.android:/callback`, or `element://connect`, which carries an
/// authority. An entry ending in a colon (`io.element.android:`) names only a
/// scheme, while a bare entry names a host and a scheme alike. The comparison
/// ignores case, and an unparsable URI never matches.
#[must_use]
pub fn redirect_allowlisted(allowed: &[String], uri: &str) -> bool {
	let Ok(url) = Url::parse(uri) else {
		return false;
	};

	let (name, by_scheme) = match url.scheme() {
		| "https" => (url.host_str(), false),
		| "http" if is_loopback(&url) => (url.host_str(), false),
		| "http" => (None, false),
		| scheme => (Some(scheme), true),
	};

	let Some(name) = name else {
		return false;
	};

	allowed
		.iter()
		.any(|entry| match entry.strip_suffix(':') {
			| Some(scheme) => by_scheme && scheme.eq_ignore_ascii_case(name),
			| None => entry.eq_ignore_ascii_case(name),
		})
}

/// Reports whether a hostname is equal to or beneath a domain name.
///
/// Matching is ASCII case-insensitive and accepts a domain with an optional
/// leading dot. A suffix only matches at a DNS label boundary. A single dot
/// matches only a hostname with a trailing dot.
#[must_use]
pub fn hostname_matches_domain(hostname: &str, domain: &str) -> bool {
	if domain == "." {
		return hostname.ends_with('.');
	}

	let domain = domain.strip_prefix('.').unwrap_or(domain);

	if domain.is_empty() {
		return false;
	}

	if hostname.eq_ignore_ascii_case(domain) {
		return true;
	}

	let Some(separator) = hostname
		.len()
		.checked_sub(domain.len())
		.and_then(|index| index.checked_sub(1))
	else {
		return false;
	};

	let Some(suffix_start) = separator.checked_add(1) else {
		return false;
	};

	hostname.as_bytes().get(separator) == Some(&b'.')
		&& hostname
			.get(suffix_start..)
			.is_some_and(|suffix| suffix.eq_ignore_ascii_case(domain))
}

/// Whether a URL's host names the loopback interface.
///
/// That is any IPv4 or IPv6 loopback address (RFC 8252 §7.3) or the domain
/// `localhost` (§8.3), compared without regard to case. A scheme the URL
/// standard does not name special leaves an IPv4 host as a domain, so a domain
/// that is a dotted-decimal address is read as one.
#[must_use]
pub fn is_loopback(url: &Url) -> bool {
	match url.host() {
		| Some(Host::Domain(domain)) =>
			domain.eq_ignore_ascii_case("localhost")
				|| domain
					.parse()
					.is_ok_and(|ip: Ipv4Addr| ip.is_loopback()),
		| Some(Host::Ipv4(ip)) => ip.is_loopback(),
		| Some(Host::Ipv6(ip)) => ip.is_loopback(),
		| None => false,
	}
}

/// Whether two HTTP(S) URLs share an origin: scheme, host and port.
///
/// For two such URLs it answers as comparing their `Url::origin` would,
/// without building either origin. A URL of any other scheme shares no origin
/// here, even where `Url::origin` would give it one.
#[must_use]
pub fn same_http_origin(a: &Url, b: &Url) -> bool {
	let scheme = a.scheme();

	matches!(scheme, "http" | "https")
		&& scheme == b.scheme()
		&& a.host() == b.host()
		&& a.port_or_known_default() == b.port_or_known_default()
}

/// Whether a raw URL path survives URL parsing as written.
///
/// It holds only RFC 3986 path bytes and no dot segment, even once
/// percent-decoded. A URL parser rewrites anything else: it turns a backslash
/// into a separator and resolves dot segments, so a path failing this can
/// land elsewhere than it reads.
#[must_use]
pub fn is_plain_path(path: &str) -> bool {
	path.bytes().all(is_path_byte) && !has_dot_segment(path)
}

/// Whether a byte may appear unencoded in a URL path (RFC 3986).
///
/// That is an unreserved character, a sub-delimiter, `:`, `@`, `/`, or the
/// `%` opening a percent-encoded octet. A query or fragment delimiter does
/// not qualify, nor does a space, a backslash or a control byte.
#[must_use]
pub fn is_path_byte(byte: u8) -> bool {
	is_unreserved_byte(byte) || b"%!$&'()*+,;=:@/".contains(&byte)
}

/// Appends form-encoded query pairs to a path.
///
/// With no pairs the path comes back borrowed and unchanged, without a `?`.
#[must_use]
pub fn with_query<Pairs, Key, Value>(path: &str, pairs: Pairs) -> Cow<'_, str>
where
	Pairs: ExactSizeIterator<Item = (Key, Value)>,
	Key: AsRef<str>,
	Value: AsRef<str>,
{
	match pairs.len() {
		| 0 => Cow::Borrowed(path),
		| _ => Serializer::for_suffix(format!("{path}?"), path.len().saturating_add(1))
			.extend_pairs(pairs)
			.finish()
			.into(),
	}
}

/// Drops one trailing slash, if present.
///
/// Only one goes, so `a//` becomes `a/`.
#[must_use]
pub fn strip_trailing_slash(value: &str) -> &str { value.strip_suffix('/').unwrap_or(value) }

/// Whether a URL path holds a `.` or `..` segment once percent-decoded.
///
/// An encoded slash separates segments as a literal one does, so `%2e%2E`
/// and `a%2F..` both count. Only one level of encoding is decoded.
#[must_use]
pub fn has_dot_segment(path: &str) -> bool {
	path.split('/')
		.flat_map(|part| part.split("%2F"))
		.flat_map(|part| part.split("%2f"))
		.any(is_dot_segment)
}

fn is_dot_segment(segment: &str) -> bool {
	strip_dot(segment).is_some_and(|rest| rest.is_empty() || strip_dot(rest) == Some(""))
}

fn strip_dot(segment: &str) -> Option<&str> {
	segment.strip_prefix('.').or_else(|| {
		segment
			.get(..3)
			.filter(|unit| unit.eq_ignore_ascii_case("%2e"))
			.and_then(|_| segment.get(3..))
	})
}

/// Formats a request URI without exposing sensitive components.
///
/// Query values are always replaced. A matched route template can replace
/// concrete path parameters when the caller has one.
pub struct SanitizedUri<'a> {
	uri: &'a Uri,
	path: Option<&'a str>,
}

impl<'a> SanitizedUri<'a> {
	/// Creates a redacted display wrapper for a request URI.
	///
	/// The original path is retained, while any query value is replaced.
	#[must_use]
	pub const fn new(uri: &'a Uri) -> Self { Self { uri, path: None } }

	/// Uses a route template instead of concrete path parameters.
	///
	/// Query values remain replaced when the URI contains a query.
	#[must_use]
	pub const fn with_path(uri: &'a Uri, path: &'a str) -> Self { Self { uri, path: Some(path) } }
}

impl Display for SanitizedUri<'_> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		let path = self.path.unwrap_or_else(|| self.uri.path());

		match self.uri.query() {
			| Some(_) => write!(f, "{path}?<redacted>"),
			| None => f.write_str(path),
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn same_http_origin_compares_scheme_host_and_port() {
		let url = |url: &str| Url::parse(url).expect("test URL parses");
		let start = url("https://idp.example/picture/a");
		let cases = [
			("https://idp.example/other?x=1", true),
			("https://IDP.example:443/b", true),
			("http://idp.example/a", false),
			("https://idp.example:8443/a", false),
			("https://cdn.idp.example/a", false),
			("https://127.0.0.1/a", false),
		];

		for (other, same) in cases {
			assert_eq!(same_http_origin(&start, &url(other)), same, "{other}");
			assert_eq!(start.origin() == url(other).origin(), same, "{other}");
		}

		let opaque = url("data:image/png,x");
		let websocket = url("wss://idp.example/a");

		assert!(!same_http_origin(&opaque, &opaque));
		assert!(!same_http_origin(&websocket, &websocket));
	}

	#[test]
	fn allowlist_names_http_by_host_and_other_uris_by_scheme() {
		let allowed = [
			"listed.example",
			"localhost",
			"127.0.0.1",
			"[::1]",
			"element",
			"io.element.android",
			"Com.Example.Client:",
		]
		.map(ToOwned::to_owned);

		let connect = ["connect".to_owned()];
		let https = ["https:".to_owned()];
		let localhost = ["localhost:".to_owned()];
		let cases = [
			"https://listed.example/x",
			"https://listed.example:8443/x",
			"https://LISTED.example/x",
			"http://localhost:1234/x",
			"http://127.0.0.1/x",
			"http://[::1]/x",
			"element://connect",
			"ELEMENT://connect",
			"io.element.android:/callback",
			// A bare entry names a host and a scheme alike.
			"listed.example:/x",
			"https://io.element.android/x",
			"com.example.client:/callback",
			"COM.example.client:/callback",
			"com.example.client://callback",
		]
		.into_iter()
		.map(|uri| (&allowed[..], uri, true))
		.chain(
			[
				"http://listed.example/x",
				"evil://listed.example/x",
				"https://other.example/x",
				"https://com.example.client/x",
				"com.example.client.extra:/callback",
				"not a uri",
			]
			.into_iter()
			.map(|uri| (&allowed[..], uri, false)),
		)
		.chain([
			(&connect[..], "element://connect", false),
			(&https[..], "https://listed.example/x", false),
			(&localhost[..], "http://localhost:1234/x", false),
			(&[][..], "https://listed.example/x", false),
		]);

		// Every row is checked before failing, so one run reports each wrong row.
		let wrong: Vec<_> = cases
			.filter(|&(allowed, uri, named)| redirect_allowlisted(allowed, uri) != named)
			.map(|(_, uri, named)| (uri, named))
			.collect();

		assert!(wrong.is_empty(), "{wrong:?}");
	}

	#[test]
	fn dot_segments_are_found_through_one_encoding() {
		for path in [
			"/a/./b",
			"/a/../b",
			"/a/..",
			"..",
			"/a/%2e%2e/b",
			"/a/%2E./b",
			"/a/.%2e",
			"/a/%2e/b",
			"/a%2F..%2Fb",
			"/a%2f.",
		] {
			assert!(has_dot_segment(path), "{path}");
		}

		for path in [
			"/a/b",
			"/a/.../b",
			"/a/.b/c",
			"/a/b.",
			"/a/%252e%252e/b",
			"/a/%2e%2e%2e",
			"/a/%2",
			"",
			"/",
		] {
			assert!(!has_dot_segment(path), "{path}");
		}
	}

	#[test]
	fn path_bytes_exclude_query_fragment_and_whitespace() {
		assert!(
			"/_matrix/federation/v1/a%20b:c@d!$&'()*+,;=-._~"
				.bytes()
				.all(is_path_byte)
		);

		for byte in [b'?', b'#', b' ', b'\\', b'"', b'<', b'^', b'`', b'{', b'|', 0, 0x7F, 0x80] {
			assert!(!is_path_byte(byte), "{byte:#x}");
		}
	}

	#[test]
	fn plain_paths_hold_no_rewritable_byte_or_segment() {
		assert!(is_plain_path("/_matrix/client/v1/rtc/livekit/get_token"));
		assert!(is_plain_path("/a/%2Fb/.c"));

		for path in ["/a/../b", "/a/%2e%2e/b", "/a/x\\..\\..\\b", "/a b", "/a?b", "/a#b"] {
			assert!(!is_plain_path(path), "{path}");
		}
	}

	#[test]
	fn query_pairs_are_form_encoded_onto_the_path() {
		let none: [(&str, &str); 0] = [];

		assert!(matches!(with_query("/p", none.into_iter()), Cow::Borrowed("/p")));
		assert_eq!(
			with_query("/p", [("a", "1 2"), ("b&", "=")].into_iter()),
			"/p?a=1+2&b%26=%3D"
		);
	}

	#[test]
	fn one_trailing_slash_is_stripped() {
		for (value, expected) in [("a", "a"), ("a/", "a"), ("a//", "a/"), ("/", ""), ("", "")] {
			assert_eq!(strip_trailing_slash(value), expected, "{value}");
		}
	}

	#[test]
	fn redacts_query() {
		let uri: Uri = "/_matrix/client/v3/sync?access_token=syt_realtoken"
			.parse()
			.expect("valid uri");

		let out = SanitizedUri::new(&uri).to_string();

		assert_eq!(out, "/_matrix/client/v3/sync?<redacted>");
		assert!(!out.contains("access_token"));
		assert!(!out.contains("syt_realtoken"));
	}

	#[test]
	fn preserves_path_without_query() {
		let uri: Uri = "/_matrix/client/v3/sync"
			.parse()
			.expect("valid uri");

		assert_eq!(SanitizedUri::new(&uri).to_string(), "/_matrix/client/v3/sync");
	}

	#[test]
	fn replaces_concrete_path_parameters() {
		let uri = Uri::builder()
			.path_and_query(
				"/_matrix/client/unstable/org.matrix.msc4140/delayed_events/secret?action=send",
			)
			.build()
			.expect("valid uri");

		let out = SanitizedUri::with_path(
			&uri,
			"/_matrix/client/unstable/org.matrix.msc4140/delayed_events/{delay_id}",
		)
		.to_string();

		assert_eq!(
			out,
			"/_matrix/client/unstable/org.matrix.msc4140/delayed_events/{delay_id}?<redacted>"
		);
		assert!(!out.contains("secret"));
	}
}
