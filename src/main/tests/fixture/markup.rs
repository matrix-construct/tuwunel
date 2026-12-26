//! Reads addresses and form fields out of the server's pages, as a browser
//! would.
//!
//! Only a binary declaring it by path compiles it, so the boot fixture's other
//! binaries stay free of its dead code.

use tuwunel_core::itertools::Itertools;

/// Every value of the attribute `name`, unescaped, in the page's order.
///
/// It reads what this server writes: double-quoted values after a space, and the
/// entities its escaping produces.
pub(crate) fn attributes<'a>(
	html: &'a str,
	name: &str,
) -> impl Iterator<Item = String> + use<'a> {
	let opening = format!(" {name}=");

	html.split('"')
		.tuple_windows()
		.filter(move |(before, _)| before.ends_with(&opening))
		.map(|(_, value)| unescape(value))
}

pub(crate) fn unescape(value: &str) -> String {
	[
		("&lt;", "<"),
		("&gt;", ">"),
		("&quot;", "\""),
		("&#39;", "'"),
		("&#96;", "`"),
		("&#123;", "{"),
		("&#125;", "}"),
		("&amp;", "&"),
	]
	.into_iter()
	.fold(value.to_owned(), |value, (entity, character)| value.replace(entity, character))
}
