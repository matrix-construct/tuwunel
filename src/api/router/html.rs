//! Markup shared by browser-facing pages.
//!
//! The account and single sign-on pages share the page head and the provider
//! list. The built-in sign-up page shares its fields with the pages that
//! complete one step of a registration.

use std::fmt::Write;

use tuwunel_core::{
	config::TermsPolicy,
	utils::{BoolExt, html::escape_template_value},
};

/// Head elements for the account and sign-in pages.
///
/// Declares the character set and viewport and links the shared account
/// stylesheet.
pub static ACCOUNT_HEAD: &str = r#"
	<meta charset="UTF-8">
	<meta name="viewport" content="width=device-width, initial-scale=1">
	<link rel="stylesheet" href="/_tuwunel/oidc/account.css">
"#;

/// The form field for a registration token.
///
/// The form sends it as `registration_token`, and a browser refuses to send it
/// empty.
pub static TOKEN_FIELD: &str = r#"<label for="auth-token">Registration token</label>
				<input id="auth-token" type="text" name="registration_token" autocomplete="off" placeholder="Enter your token" required>"#;

/// Renders a page that states the outcome of an action.
///
/// The title is the page's heading too. Both texts are escaped, braces included.
#[must_use]
pub fn message_page(title: &str, message: &str) -> String {
	let title = escape_template_value(title);
	let message = escape_template_value(message);

	format!(
		r#"
<!DOCTYPE html>
<html lang="en">
	<head>
		{ACCOUNT_HEAD}
		<title>{title}</title>
	</head>
	<body>
		<h1>{title}</h1>
		<p>{message}</p>
	</body>
</html>"#
	)
}

/// Renders why a form was refused, or nothing without a reason.
///
/// The text is escaped, braces included.
#[must_use]
pub fn error_block(error: Option<&str>) -> String {
	error
		.map(|message| format!(r#"<p class="err">{}</p>"#, escape_template_value(message)))
		.unwrap_or_default()
}

/// Renders the registration terms as links with one checkbox, or nothing
/// without any.
///
/// Each document appears in English when it has that translation, and otherwise
/// in its first one. Names and addresses are escaped, braces included.
#[must_use]
pub fn terms_block<'a, Policies>(policies: Policies) -> String
where
	Policies: IntoIterator<Item = &'a TermsPolicy>,
{
	let links = policies
		.into_iter()
		.filter_map(|policy| {
			policy
				.translations
				.get("en")
				.or_else(|| policy.translations.values().next())
		})
		.fold(String::new(), |mut links, translation| {
			write!(
				links,
				r#"<li><a href="{}" target="_blank" rel="noopener noreferrer">{}</a></li>"#,
				escape_template_value(translation.url.as_str()),
				escape_template_value(&translation.name),
			)
			.ok();

			links
		});

	links
		.is_empty()
		.is_false()
		.then(|| {
			format!(
				r#"<fieldset class="terms"><legend>Terms</legend><ul>{links}</ul><label><input type="checkbox" name="accept_terms" value="on" required> I accept the terms above.</label></fieldset>"#
			)
		})
		.unwrap_or_default()
}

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
