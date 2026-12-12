use ruma::{api::client::device::Device, user_id};
use serde_html_form::from_bytes;
use serde_json::{from_value, json};

use super::{
	ACCOUNT_MANAGEMENT_ACTIONS_SUPPORTED, AccountCallbackParams, normalize_account_action,
	session_view::session_page,
};

#[test]
fn stable_names_map_to_aliases() {
	assert_eq!(normalize_account_action("org.matrix.devices_list"), "org.matrix.sessions_list");
	assert_eq!(normalize_account_action("org.matrix.device_view"), "org.matrix.session_view");
	assert_eq!(normalize_account_action("org.matrix.device_delete"), "org.matrix.session_end");
}

#[test]
fn aliases_and_others_pass_through() {
	for action in [
		"org.matrix.sessions_list",
		"org.matrix.session_view",
		"org.matrix.session_end",
		"org.matrix.profile",
		"org.matrix.account_deactivate",
		"org.matrix.cross_signing_reset",
	] {
		assert_eq!(normalize_account_action(action), action);
	}
}

#[test]
fn stable_actions_are_advertised() {
	for action in [
		"org.matrix.profile",
		"org.matrix.devices_list",
		"org.matrix.device_view",
		"org.matrix.device_delete",
		"org.matrix.account_deactivate",
		"org.matrix.cross_signing_reset",
	] {
		assert!(ACCOUNT_MANAGEMENT_ACTIONS_SUPPORTED.contains(&action));
	}
}

#[test]
fn repeated_device_ids_parse() {
	let form = b"action=org.matrix.session_end&device_id=FIRST&device_id=SECOND&loginToken=TOKEN";
	let params: AccountCallbackParams = from_bytes(form).expect("callback form");

	assert_eq!(params.device_ids.as_slice(), ["FIRST", "SECOND"]);
	assert_eq!(params.login_token.as_deref(), Some("TOKEN"));
}

#[test]
fn single_and_absent_device_ids_parse() {
	let params: AccountCallbackParams = from_bytes(b"device_id=ONLY").expect("callback form");

	assert_eq!(params.device_ids.as_slice(), ["ONLY"]);

	let params: AccountCallbackParams =
		from_bytes(b"action=org.matrix.sessions_list").expect("callback form");

	assert!(params.device_ids.is_empty(), "{:?}", params.device_ids);

	// Every sign-in leg carries an empty `device_id` to the callback.
	let params: AccountCallbackParams =
		from_bytes(b"action=org.matrix.sessions_list&device_id=").expect("callback form");

	assert_eq!(params.device_ids.as_slice(), [""]);
}

#[test]
fn repeated_action_is_refused() {
	let form = b"action=org.matrix.session_end&action=org.matrix.session_end";
	let result: Result<AccountCallbackParams, _> = from_bytes(form);

	result.expect_err("one action only");
}

#[test]
fn session_page_shows_values_as_written() {
	// Each value spells a placeholder that the page fills after that value.
	let device: Device = from_value(json!({
		"device_id": "{uid}",
		"display_name": "{id} {tok}",
		"last_seen_ip": "{ts_cell}",
	}))
	.expect("device");

	let page = session_page(user_id!("@alice:example.com"), &device, "{ip}");
	let name = "&#123;id&#125; &#123;tok&#125;";

	assert!(page.contains(&format!("<title>Session: {name}</title>")), "{page}");
	assert!(page.contains(&format!("<dt>Name</dt><dd>{name}</dd>")), "{page}");
	assert!(page.contains("<dd><code>&#123;uid&#125;</code></dd>"), "{page}");
	assert!(page.contains("<dt>Last seen IP</dt><dd>&#123;ts_cell&#125;</dd>"), "{page}");
	assert!(page.contains("device_id=%7Buid%7D&loginToken=&#123;ip&#125;\""), "{page}");
}
