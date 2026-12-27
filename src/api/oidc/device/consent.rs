use const_str::format as const_format;
use ruma::UserId;
use tuwunel_api::router::ACCOUNT_HEAD;
use tuwunel_core::utils::html::escape as html_escape;
use tuwunel_service::oauth::server::format_user_code;

pub(super) struct Consent<'a> {
	pub(super) user_id: &'a UserId,
	pub(super) client_label: &'a str,
	pub(super) user_code: &'a str,
	pub(super) scope: &'a str,

	/// Markup, already escaped.
	pub(super) links: &'a str,

	pub(super) login_token: &'a str,

	/// Whether the page offers to switch to another account.
	pub(super) switch: bool,
}

pub(super) fn consent_html(
	Consent {
		user_id,
		client_label,
		user_code,
		scope,
		links,
		login_token,
		switch,
	}: Consent<'_>,
) -> String {
	// Markup, its values escaped, then token first and free-form client last: a later replace
	// fills a placeholder left in a request value.
	PAGE_HTML
		.replace("{switch}", switch.then_some(SWITCH_HTML).unwrap_or_default())
		.replace("{links}", links)
		.replace("{token}", &html_escape(login_token))
		.replace("{code_value}", &html_escape(user_code))
		.replace("{code_display}", &html_escape(&format_user_code(user_code)))
		.replace("{user}", &html_escape(user_id.as_str()))
		.replace("{scope}", &html_escape(scope))
		.replace("{client}", &html_escape(client_label))
}

static PAGE_HTML: &str = const_format!(
	r#"
<!DOCTYPE html>
<html lang="en">
	<head>
		{ACCOUNT_HEAD}
		<title>Authorize device</title>
	</head>
	<body>
		<h1>Authorize device</h1>
		<p>
			Another device is asking to sign in to your account,
			<strong>{{user}}</strong>.
		</p>
		<p>Application: <strong>{{client}}</strong></p>
		<p>Code: <code>{{code_display}}</code></p>
		<p>Requested access: <code>{{scope}}</code></p>
		{{links}}
		<p class="warn">
			Approve only if you started this sign-in yourself. Approving gives this
			device access to your account.
		</p>
		<form method="POST" action="/_tuwunel/oidc/device_callback">
			<input type="hidden" name="user_code" value="{{code_value}}">
			<input type="hidden" name="loginToken" value="{{token}}">
			<button type="submit" name="action" value="approve" class="primary">
				Approve
			</button>
			<button type="submit" name="action" value="deny" class="danger">
				Deny
			</button>
			{{switch}}
		</form>
	</body>
</html>"#
);

/// The account switch, offered only with the built-in login page.
///
/// It releases the request from this account and signs the browser out, so
/// the sign-in can continue as someone else.
static SWITCH_HTML: &str = r#"<p class="meta">
				Not you?
				<button type="submit" name="action" value="switch">
					Use another account
				</button>
			</p>"#;
