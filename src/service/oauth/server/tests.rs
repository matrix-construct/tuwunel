use super::narrow_scope;

#[test]
fn narrow_scope_keeps_known_drops_unknown() {
	let requested = "openid urn:matrix:client:api:* urn:matrix:client:device:ABCDEFGHIJ custom:x";

	let (granted, device) = narrow_scope(requested, false).expect("narrows");

	assert_eq!(granted, "openid urn:matrix:client:api:* urn:matrix:client:device:ABCDEFGHIJ");
	assert_eq!(device.as_deref(), Some("ABCDEFGHIJ"));
}

#[test]
fn narrow_scope_strict_rejects_unknown() {
	narrow_scope("openid custom:x", true).unwrap_err();
	narrow_scope("openid custom:x", false).unwrap();
}

#[test]
fn narrow_scope_accepts_unstable_device_spelling() {
	let scope = "urn:matrix:org.matrix.msc2967.client:device:DEV0123456";
	let (_granted, device) = narrow_scope(scope, false).expect("narrows");

	assert_eq!(device.as_deref(), Some("DEV0123456"));
}

#[test]
fn narrow_scope_rejects_two_device_scopes() {
	let two = "urn:matrix:client:device:AAAAAAAAAA urn:matrix:client:device:BBBBBBBBBB";

	narrow_scope(two, false).unwrap_err();
}

#[test]
fn narrow_scope_accepts_base64_device_id() {
	let scope = "urn:matrix:client:device:wjLpTLRqbqBzLs63aYaEv2Boi6cFEbbM/V+afGmU5+0";
	let (_granted, device) = narrow_scope(scope, false).expect("narrows");

	assert_eq!(device.as_deref(), Some("wjLpTLRqbqBzLs63aYaEv2Boi6cFEbbM/V+afGmU5+0"));
}

#[test]
fn narrow_scope_rejects_invalid_device_id() {
	narrow_scope("urn:matrix:client:device:bad\"id", false).unwrap_err();
	narrow_scope("urn:matrix:client:device:bad\\id", false).unwrap_err();
}
