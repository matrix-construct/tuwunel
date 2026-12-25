//! HTTP content-disposition selection and filename sanitization.
//!
//! Media types are checked against the safe-inline list before selecting a
//! disposition. Optional filenames lose their control characters before header
//! construction.

use ruma::http_headers::{ContentDisposition, ContentDispositionType};

use crate::{debug_info, utils::BoolExt};

/// as defined by MSC2702
const ALLOWED_INLINE_CONTENT_TYPES: [&str; 26] = [
	// keep sorted
	"application/json",
	"application/ld+json",
	"audio/aac",
	"audio/flac",
	"audio/mp4",
	"audio/mpeg",
	"audio/ogg",
	"audio/wav",
	"audio/wave",
	"audio/webm",
	"audio/x-flac",
	"audio/x-pn-wav",
	"audio/x-wav",
	"image/apng",
	"image/avif",
	"image/gif",
	"image/jpeg",
	"image/png",
	"image/webp",
	"text/css",
	"text/csv",
	"text/plain",
	"video/mp4",
	"video/ogg",
	"video/quicktime",
	"video/webm",
];

/// Returns a Content-Disposition of `attachment` or `inline`, depending on the
/// Content-Type against MSC2702 list of safe inline Content-Types
/// (`ALLOWED_INLINE_CONTENT_TYPES`)
#[must_use]
pub fn content_disposition_type(content_type: Option<&str>) -> ContentDispositionType {
	let Some(content_type) = content_type else {
		debug_info!("No Content-Type was given, assuming attachment for Content-Disposition");
		return ContentDispositionType::Attachment;
	};

	debug_assert!(
		ALLOWED_INLINE_CONTENT_TYPES.is_sorted(),
		"ALLOWED_INLINE_CONTENT_TYPES is not sorted"
	);

	let essence = content_type_essence(content_type);

	// The list is lowercase and ordered bytewise, so folding the needle's case as
	// it is compared searches the same order without copying it.
	let allowed = ALLOWED_INLINE_CONTENT_TYPES
		.binary_search_by(|allowed| {
			allowed.bytes().cmp(
				essence
					.bytes()
					.map(|byte| byte.to_ascii_lowercase()),
			)
		})
		.is_ok();

	if allowed {
		ContentDispositionType::Inline
	} else {
		ContentDispositionType::Attachment
	}
}

/// Whether a Content-Type names the given media type.
///
/// Media types are case-insensitive per RFC 9110 section 8.3.1, so the
/// comparison folds case rather than requiring an exact spelling.
#[inline]
#[must_use]
pub fn content_type_is(content_type: Option<&str>, essence: &str) -> bool {
	content_type.is_some_and(|content_type| {
		content_type_essence(content_type).eq_ignore_ascii_case(essence)
	})
}

/// Whether a Content-Type names a media type of the given top-level type.
///
/// The top-level type folds case like the rest of a media type, and a value
/// whose subtype is not a token (RFC 9110 section 5.6.2) names no media type.
#[inline]
#[must_use]
pub fn content_type_class_is(content_type: &str, class: &str) -> bool {
	content_type_essence(content_type)
		.split_once('/')
		.is_some_and(|(kind, subtype)| kind.eq_ignore_ascii_case(class) && is_token(subtype))
}

fn is_token(value: &str) -> bool {
	const DELIMITERS: &[u8] = b"!#$%&'*+-.^_`|~";

	!value.is_empty()
		&& value
			.bytes()
			.all(|byte| byte.is_ascii_alphanumeric() || DELIMITERS.contains(&byte))
}

/// Fold a Content-Type's media type to lowercase.
///
/// The media type is trimmed like its essence; parameters are kept as sent,
/// since a parameter value may be case-sensitive.
#[must_use]
pub fn content_type_lowercase(content_type: &str) -> impl Iterator<Item = char> + '_ {
	let end = content_type
		.find(';')
		.unwrap_or(content_type.len());

	let (essence, parameters) = content_type.split_at(end);

	essence
		.trim()
		.chars()
		.map(|c| c.to_ascii_lowercase())
		.chain(parameters.chars())
}

/// The media type of a Content-Type, without its parameters.
///
/// A header value is `type/subtype` followed by optional `;` parameters, and
/// callers deciding what a body is must weigh only the former: a parameter that
/// merely contains a media type does not make the body that type.
#[inline]
#[must_use]
pub fn content_type_essence(content_type: &str) -> &str {
	content_type
		.split(';')
		.next()
		.unwrap_or(content_type)
		.trim()
}

/// creates the final Content-Disposition based on whether the filename exists
/// or not, or if a requested filename was specified (media download with
/// filename)
///
/// if filename exists:
/// `Content-Disposition: attachment/inline; filename=filename.ext`
///
/// else: `Content-Disposition: attachment/inline`
pub fn make_content_disposition(
	content_disposition: Option<&ContentDisposition>,
	content_type: Option<&str>,
	filename: Option<&str>,
) -> ContentDisposition {
	ContentDisposition::new(content_disposition_type(content_type)).with_filename(
		filename
			.or_else(|| {
				content_disposition
					.and_then(|content_disposition| content_disposition.filename.as_deref())
			})
			.and_then(sanitise_filename),
	)
}

/// The file name without its control characters, or none if nothing is left.
///
/// Everything else is the uploader's to choose. Quoting and encoding belong to
/// the header, and whoever saves the file decides what its system can store.
fn sanitise_filename(filename: &str) -> Option<String> {
	let name: String = filename
		.chars()
		.filter(|c| !c.is_control())
		.collect();

	name.is_empty().is_false().then_some(name)
}

#[cfg(test)]
mod tests {
	use ruma::http_headers::ContentDisposition;

	use super::{content_type_class_is, content_type_lowercase, make_content_disposition};

	/// A name survives being stored, read back and served.
	///
	/// The stored key and the served header are both the written form.
	#[test]
	fn a_file_name_is_kept_whole() {
		for name in [
			"Report 10:30?.pdf",
			"a/b\\c \"d\" <e>|*.txt",
			"CON",
			" .hidden. ",
			"\u{5831}\u{544A}: 10%.pdf",
		] {
			let stored = make_content_disposition(None, None, Some(name)).to_string();
			let stored: ContentDisposition = stored.parse().expect("the stored form parses");
			let served = make_content_disposition(Some(&stored), None, None).to_string();
			let served: ContentDisposition = served.parse().expect("the served form parses");

			assert_eq!(served.filename.as_deref(), Some(name));
		}
	}

	#[test]
	fn a_file_name_loses_its_control_characters() {
		for (name, kept) in [
			("a\r\nb\t.txt", Some("ab.txt")),
			("\u{7F}\u{85}c", Some("c")),
			("\r\n", None),
			("", None),
		] {
			let disposition = make_content_disposition(None, None, Some(name));

			assert_eq!(disposition.filename.as_deref(), kept, "{name:?}");
		}
	}

	#[test]
	fn content_type_essence_drops_parameters() {
		use super::content_type_essence;

		assert_eq!(content_type_essence("text/html; charset=utf-8"), "text/html");
		assert_eq!(content_type_essence(" text/html "), "text/html");
		assert_eq!(content_type_essence("text/html"), "text/html");
	}

	#[test]
	fn content_type_is_matches_any_case() {
		use super::content_type_is;

		for content_type in ["text/html", "Text/HTML", "TEXT/HTML", "text/HTML; charset=utf-8"] {
			assert!(content_type_is(Some(content_type), "text/html"), "{content_type} is html");
		}
	}

	#[test]
	fn content_type_is_rejects_other_types() {
		use super::content_type_is;

		for content_type in
			["application/json; x=text/html", "text/plain", "application/xhtml+xml"]
		{
			assert!(
				!content_type_is(Some(content_type), "text/html"),
				"{content_type} is not html"
			);
		}

		assert!(!content_type_is(None, "text/html"), "an absent content type is not html");
	}

	#[test]
	fn content_type_class_is_matches_any_case() {
		for content_type in
			["image/png", "Image/PNG", "IMAGE/png; charset=binary", "Image/SVG+XML"]
		{
			assert!(content_type_class_is(content_type, "image"), "{content_type} is an image");
		}
	}

	#[test]
	fn content_type_class_is_requires_a_token_subtype() {
		for content_type in [
			"image/",
			"image/ ; charset=binary",
			"image",
			"imagery/png",
			"",
			"Image//png",
			"Image/ png",
			"Image/png extra",
		] {
			assert!(
				!content_type_class_is(content_type, "image"),
				"{content_type} is not an image"
			);
		}
	}

	#[test]
	fn content_type_lowercase_keeps_parameters() {
		for (content_type, lowercase) in [
			("Image/PNG", "image/png"),
			("image/png", "image/png"),
			("IMAGE/SVG+XML; charset=ISO-8859-1", "image/svg+xml; charset=ISO-8859-1"),
			(" Image/PNG ; Name=X", "image/png; Name=X"),
		] {
			assert!(
				content_type_lowercase(content_type).eq(lowercase.chars()),
				"{content_type} folds to {lowercase}"
			);
		}
	}

	#[test]
	fn inline_disposition_ignores_case_and_parameters() {
		use ruma::http_headers::ContentDispositionType;

		use super::content_disposition_type;

		for content_type in
			["image/png", "IMAGE/PNG", "Image/Png; charset=binary", " text/plain "]
		{
			assert!(
				matches!(
					content_disposition_type(Some(content_type)),
					ContentDispositionType::Inline
				),
				"{content_type} is safe to inline"
			);
		}
	}

	#[test]
	fn everything_else_is_an_attachment() {
		use ruma::http_headers::ContentDispositionType;

		use super::content_disposition_type;

		for content_type in [Some("text/html"), Some("application/octet-stream"), Some(""), None]
		{
			assert!(
				matches!(
					content_disposition_type(content_type),
					ContentDispositionType::Attachment
				),
				"{content_type:?} is not safe to inline"
			);
		}
	}
}
