//! Markup shared by browser-facing pages.
//!
//! The account and single sign-on pages share the page head and the provider
//! list.

use std::fmt::Write;

use tuwunel_core::utils::{BoolExt, html::escape_template_value};

/// Head elements for the account and sign-in pages.
///
/// Declares the character set and viewport and links the shared account
/// stylesheet.
pub static ACCOUNT_HEAD: &str = r#"
	<meta charset="UTF-8">
	<meta name="viewport" content="width=device-width, initial-scale=1">
	<link rel="stylesheet" href="/_tuwunel/oidc/account.css">
"#;

/// Renders providers as a titled list of links, or nothing without any.
///
/// Each pair is the address a link leads to and the name it shows. Both are
/// escaped, braces included, so a template can fill in the result ahead of its
/// other placeholders.
#[must_use]
pub fn provider_links<'a, Links, Address>(heading: &str, links: Links) -> String
where
	Links: IntoIterator<Item = (Address, &'a str)>,
	Address: AsRef<str>,
{
	let options = links
		.into_iter()
		.fold(String::new(), |mut out, (address, name)| {
			write!(
				out,
				r#"<li><a href="{}">{}</a></li>"#,
				escape_template_value(address.as_ref()),
				escape_template_value(name),
			)
			.ok();

			out
		});

	options
		.is_empty()
		.is_false()
		.then(|| {
			format!(
				r#"<section class="sso-options"><h2>{heading}</h2><ul>{options}</ul></section>"#
			)
		})
		.unwrap_or_default()
}
