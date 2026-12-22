use std::{
	any::TypeId,
	net::{IpAddr, Ipv4Addr},
	ops::ControlFlow,
	thread::scope,
};

use ruma::{
	CanonicalJsonValue,
	api::client::{
		device::delete_devices::v3::Request as DeleteRequest,
		keys::upload_signing_keys::v3::Request as SigningRequest,
		uiaa::{MatrixUserIdentifier, Password, UiaaInfo, UserIdentifier},
	},
	device_id, user_id,
};
use serde_json::json;
use tuwunel_core::{Result, config::Figment, utils::hash::verify_password};

use super::{MAX_REQUEST_BYTES, MAX_REQUESTS, Service};
use crate::test_utils::{SYNAPSE_TEMP123, fixture, imported_user};

const DELETE: TypeId = TypeId::of::<DeleteRequest>();
const SIGNING: TypeId = TypeId::of::<SigningRequest>();
const CLIENT: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

#[tokio::test]
async fn request_body_matches_opening_operation() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let uiaa = &fixture.services.uiaa;
	let user = user_id!("@alice:localhost");
	let device = device_id!("ALICEDEVICE");
	let body = CanonicalJsonValue::try_from(json!({"master_key": {}})).expect("canonical body");
	let retained = |route| uiaa.get_uiaa_request(user, Some(device), "session", route);

	uiaa.set_uiaa_request(user, device, "session", &body, SIGNING);
	assert!(retained(DELETE).is_none());
	assert_eq!(retained(SIGNING), Some(body));

	Ok(())
}

#[tokio::test]
async fn request_bodies_are_bounded_and_released() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let uiaa = &fixture.services.uiaa;
	let user_id = user_id!("@alice:localhost");
	let device_id = device_id!("ALICEDEVICE");

	let open = |session: &str, pad: usize| {
		let info = UiaaInfo {
			session: Some(session.to_owned()),
			..Default::default()
		};

		let body = json!({ "devices": [], "pad": "x".repeat(pad) });
		let body = CanonicalJsonValue::try_from(body).expect("canonical request body");

		uiaa.create(user_id, device_id, &info, &body, DELETE);
	};

	let retained = |session: &str| {
		uiaa.get_uiaa_request(user_id, Some(device_id), session, DELETE)
			.is_some()
	};

	for session in 0..=MAX_REQUESTS {
		open(&session.to_string(), 0);
	}

	assert!(!retained("0"), "the least recently used body is dropped");
	assert!(retained("1"));
	open("recent", 0);
	assert!(!retained("2"), "reading a body promotes its recency");
	assert!(retained("1"));

	open("oversized", MAX_REQUEST_BYTES);
	assert!(!retained("oversized"), "an oversized body is not kept");

	uiaa.update_uiaa_session(user_id, device_id, "1", None);
	assert!(!retained("1"), "a finished session releases its body");

	byte_boundaries(uiaa);
	structured_and_concurrent(uiaa);

	Ok(())
}

#[tokio::test]
async fn password_reentry_upgrades_an_imported_bcrypt_hash() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let user_id = user_id!("@imported:localhost");
	let reenter = async |password: &str| {
		let identifier = MatrixUserIdentifier::new(user_id.localpart().to_owned());
		let password = Password::new(UserIdentifier::Matrix(identifier), password.to_owned());

		services
			.uiaa
			.verify_password(user_id, &mut UiaaInfo::default(), &password, CLIENT)
			.await
	};

	imported_user(services, user_id, SYNAPSE_TEMP123).await?;

	assert_eq!(reenter("temp321").await?, ControlFlow::Break(false));
	assert_eq!(services.users.password_hash(user_id).await?, SYNAPSE_TEMP123);
	assert_eq!(reenter("temp123").await?, ControlFlow::Continue(()));

	let upgraded = services.users.password_hash(user_id).await?;

	assert!(upgraded.starts_with("$argon2id$"), "{upgraded}");
	verify_password("temp123", &upgraded)
}

fn byte_boundaries(uiaa: &Service) {
	let user_id = user_id!("@alice:localhost");
	let device_id = device_id!("ALICEDEVICE");
	let payload = MAX_REQUEST_BYTES
		.saturating_sub(user_id.as_str().len())
		.saturating_sub(device_id.as_str().len())
		.saturating_sub("exact".len())
		.saturating_sub(2);

	let exact = CanonicalJsonValue::String("x".repeat(payload));
	let over = CanonicalJsonValue::String("x".repeat(payload.saturating_add(1)));

	uiaa.set_uiaa_request(user_id, device_id, "exact", &exact, SIGNING);
	uiaa.set_uiaa_request(user_id, device_id, "large", &over, SIGNING);
	assert_eq!(uiaa.get_uiaa_request(user_id, Some(device_id), "exact", SIGNING), Some(exact));
	assert!(
		uiaa.get_uiaa_request(user_id, Some(device_id), "large", SIGNING)
			.is_none()
	);

	let device = "x".repeat(MAX_REQUEST_BYTES);
	let device = device.as_str().into();
	let small = CanonicalJsonValue::Null;

	uiaa.set_uiaa_request(user_id, device, "key", &small, SIGNING);
	assert!(
		uiaa.get_uiaa_request(user_id, Some(device), "key", SIGNING)
			.is_none()
	);

	let session = "x".repeat(MAX_REQUEST_BYTES);

	uiaa.set_uiaa_request(user_id, device_id, &session, &small, SIGNING);
	assert!(
		uiaa.get_uiaa_request(user_id, Some(device_id), &session, SIGNING)
			.is_none()
	);
}

fn structured_and_concurrent(uiaa: &Service) {
	let user_id = user_id!("@alice:localhost");
	let device_id = device_id!("ALICEDEVICE");
	let body = json!({
		"master_key": {
			"user_id": user_id,
			"usage": ["master"],
			"keys": {"ed25519:key": "key"}
		},
		"nested": [[null, {}, [], true, 0]]
	});

	let body = CanonicalJsonValue::try_from(body).expect("canonical body");

	uiaa.set_uiaa_request(user_id, device_id, "structured", &body, SIGNING);
	assert_eq!(
		uiaa.get_uiaa_request(user_id, Some(device_id), "structured", SIGNING),
		Some(body.clone())
	);

	let body = &body;

	scope(|scope| {
		for worker in 0..8 {
			let _worker = scope.spawn(move || insert_concurrently(uiaa, worker, body));
		}
	});

	assert_eq!(
		uiaa.userdevicesessionid_uiaarequest
			.lock()
			.expect("locked")
			.len(),
		MAX_REQUESTS
	);
}

fn insert_concurrently(uiaa: &Service, worker: usize, body: &CanonicalJsonValue) {
	let user_id = user_id!("@alice:localhost");
	let device_id = device_id!("ALICEDEVICE");

	for sequence in 0..256 {
		let session = format!("parallel-{worker}-{sequence}");

		uiaa.set_uiaa_request(user_id, device_id, &session, body, SIGNING);
		assert!(
			uiaa.userdevicesessionid_uiaarequest
				.lock()
				.expect("locked")
				.len()
				.le(&MAX_REQUESTS)
		);
	}
}
