use std::{
	any::TypeId,
	net::{IpAddr, Ipv4Addr},
	pin::Pin,
	thread::scope,
	time::Duration,
};

use futures::pin_mut;
use ruma::{
	CanonicalJsonValue,
	api::client::{
		device::delete_devices::v3::Request as DeleteRequest,
		keys::upload_signing_keys::v3::Request as SigningRequest,
		uiaa::{
			AuthData, AuthFlow, AuthType, MatrixUserIdentifier, Password, UiaaInfo,
			UserIdentifier,
		},
	},
	device_id,
	thirdparty::Medium,
	user_id,
};
use serde_json::{Value, from_value, json};
use tokio::time::timeout;
use tuwunel_core::{Err, Result, config::Figment, utils::hash::verify_password};

use self::AuthType::{EmailIdentity, RegistrationToken, Terms};
use super::{MAX_REQUEST_BYTES, MAX_REQUESTS, Service, SessionKey, UNVALIDATED_EMAIL, refused};
use crate::{
	Services,
	registration_tokens::{TokenExpires, TokenInfo},
	test_utils::{SYNAPSE_TEMP123, fixture, imported_user},
};

const DELETE: TypeId = TypeId::of::<DeleteRequest>();
const SIGNING: TypeId = TypeId::of::<SigningRequest>();
const CLIENT: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
const SECRET: &str = "uiaa-order-client-secret";
const TOKEN: &str = "uiaa-order-token";
const OUT_OF_ORDER: &str = "Complete the stages of a flow in order.";
const UNVALIDATED: &str = "Email address has not been validated.";

/// Whether the request may go on, the stages completed, and the refusal.
///
/// A refusal is its `errcode` and its `error`, as the client reads them.
type Answer = (bool, Vec<AuthType>, Option<(String, String)>);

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
			.verify_password(user_id, &password, CLIENT)
			.await
	};

	imported_user(services, user_id, SYNAPSE_TEMP123).await?;

	assert!(!reenter("temp321").await?);
	assert_eq!(services.users.password_hash(user_id).await?, SYNAPSE_TEMP123);
	assert!(reenter("temp123").await?);

	let upgraded = services.users.password_hash(user_id).await?;

	assert!(upgraded.starts_with("$argon2id$"), "{upgraded}");
	verify_password("temp123", &upgraded)
}

/// A stage counts in its flow's turn alone, and once.
///
/// One sent early is refused before anything about it is checked, so it spends
/// no use of a token and tests no password. One sent again changes nothing. A
/// session that has a later stage already, as older versions recorded it, goes on
/// with the ones before it.
#[tokio::test]
async fn stages_are_taken_in_order_and_once() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let expires = TokenExpires { max_uses: Some(8), max_age: None };

	services
		.registration_tokens
		.create_token(Some(TOKEN), None, expires)
		.await?;

	let early = || Some(("M_FORBIDDEN".to_owned(), OUT_OF_ORDER.to_owned()));
	let sid = validated(services, "order@example.test").await?;
	let email = proof(&sid);
	let token = json!({"type": "m.login.registration_token", "token": TOKEN});
	let terms = json!({"type": "m.login.terms"});
	let whole = [RegistrationToken, EmailIdentity, Terms];

	open(services, "whole", &[&whole], &[]);
	assert_eq!(send(services, "whole", &terms).await?, (false, vec![], early()));
	assert_eq!(send(services, "whole", &email).await?, (false, vec![], early()));

	for _ in 0..2 {
		let answer = send(services, "whole", &token).await?;

		assert_eq!(answer, (false, vec![RegistrationToken], None));
		assert_eq!(uses(services).await?, 1, "one stage spends one use");
	}

	assert_eq!(
		send(services, "whole", &terms).await?,
		(false, vec![RegistrationToken], early())
	);

	assert_eq!(
		send(services, "whole", &email).await?,
		(false, vec![RegistrationToken, EmailIdentity], None)
	);

	assert_eq!(send(services, "whole", &terms).await?, (true, whole.to_vec(), None));

	// Either flow may go on from the stage they share, and neither before it.
	open(services, "forked", &[&[Terms, EmailIdentity], &[Terms, RegistrationToken]], &[]);
	assert_eq!(send(services, "forked", &token).await?, (false, vec![], early()));
	assert_eq!(uses(services).await?, 1, "a token sent early is not spent");
	assert_eq!(send(services, "forked", &terms).await?, (false, vec![Terms], None));
	assert_eq!(
		send(services, "forked", &token).await?,
		(true, vec![Terms, RegistrationToken], None)
	);

	open(services, "recorded", &[&whole], &[Terms]);
	assert_eq!(
		send(services, "recorded", &token).await?,
		(false, vec![Terms, RegistrationToken], None)
	);

	assert_eq!(
		send(services, "recorded", &email).await?,
		(true, vec![Terms, RegistrationToken, EmailIdentity], None)
	);

	password_not_offered(services).await
}

/// Requests for one session wait for each other, so no two perform a stage at
/// once.
///
/// Another session goes on meanwhile.
#[tokio::test]
async fn one_session_is_changed_by_one_request_at_a_time() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let dummy = json!({"type": "m.login.dummy"});

	open(services, "held", &[&[AuthType::Dummy]], &[]);
	open(services, "free", &[&[AuthType::Dummy]], &[]);

	let held = services
		.uiaa
		.session_mutex
		.lock(&SessionKey::from("held"))
		.await;

	let waiting = send(services, "held", &dummy);

	pin_mut!(waiting);
	assert_pending(waiting.as_mut()).await;

	assert!(send(services, "free", &dummy).await?.0);
	drop(held);
	assert!(waiting.await?.0);

	page_waits_for_the_session(services).await
}

async fn page_waits_for_the_session(services: &Services) -> Result {
	let registrant = services.uiaa.registrant()?;
	let dummy = auth_data("page", &json!({"type": "m.login.dummy"}))?;
	let info = UiaaInfo {
		flows: vec![AuthFlow::new(vec![AuthType::Dummy])],
		..Default::default()
	};

	services
		.uiaa
		.update_uiaa_session(&registrant, "".into(), "page", Some(&info));

	let held = services
		.uiaa
		.session_mutex
		.lock(&SessionKey::from("page"))
		.await;

	let waiting = services
		.uiaa
		.complete_registration_stage("page", &dummy);

	pin_mut!(waiting);
	assert_pending(waiting.as_mut()).await;

	drop(held);
	assert_eq!(waiting.await?, None);

	Ok(())
}

async fn assert_pending<Fut>(waiting: Pin<&mut Fut>)
where
	Fut: Future,
{
	let waited = timeout(Duration::from_millis(100), waiting).await;

	assert!(waited.is_err(), "the session is held by another request");
}

/// An unopened link is answered with `M_UNAUTHORIZED`, and so is a lost proof.
///
/// Only the request that finds the proof gone reports it, and the stage is then
/// asked for again.
#[tokio::test]
async fn email_stage_waits_for_the_link() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let waiting = || Some(("M_UNAUTHORIZED".to_owned(), UNVALIDATED.to_owned()));
	let terms = json!({"type": "m.login.terms"});
	let alone = json!({});
	let register = async |auth: &Value| {
		let (user, device) = (user_id!("@alice:localhost"), device_id!("ALICEDEVICE"));
		let auth = auth_data("mail", auth)?;
		let info = UiaaInfo::default();
		let answer = services
			.uiaa
			.try_auth_registration(user, device, &auth, &info, Some(CLIENT))
			.await?;

		Ok::<_, tuwunel_core::Error>(readable(answer))
	};

	open(services, "mail", &[&[EmailIdentity, Terms]], &[]);

	let pending = services
		.threepid
		.create_or_reuse_pending(
			SECRET,
			Medium::Email,
			"unopened@example.test",
			1,
			Duration::from_mins(10),
		)
		.await?;

	assert_eq!(register(&proof(&pending.sid)).await?, (false, vec![], waiting()));
	assert_eq!(register(&alone).await?, (false, vec![], None));

	let claim = (
		user_id!("@alice:localhost").to_owned(),
		device_id!("ALICEDEVICE").to_owned(),
		"mail".into(),
	);

	let claimed_then_spent = async |address: &str| {
		let sid = validated(services, address).await?;

		assert_eq!(register(&proof(&sid)).await?, (false, vec![EmailIdentity], None));
		services.threepid.redeem_claim(&claim).await?;

		Ok::<_, tuwunel_core::Error>(sid)
	};

	let sid = claimed_then_spent("spent@example.test").await?;

	assert_eq!(register(&proof(&sid)).await?, (false, vec![], waiting()));
	assert_eq!(register(&alone).await?, (false, vec![], None));
	claimed_then_spent("opened@example.test").await?;
	assert_eq!(register(&terms).await?, (false, vec![Terms], waiting()));
	assert_eq!(register(&alone).await?, (false, vec![Terms], None));

	Ok(())
}

#[tokio::test]
async fn stored_refusal_is_not_repeated() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let info = UiaaInfo {
		flows: vec![AuthFlow::new(vec![EmailIdentity])],
		..Default::default()
	};

	// Older versions stored the refusal with the session.
	let info = refused(info, UNVALIDATED_EMAIL);

	services.uiaa.update_uiaa_session(
		user_id!("@alice:localhost"),
		device_id!("ALICEDEVICE"),
		"older",
		Some(&info),
	);

	assert_eq!(send(services, "older", &json!({})).await?, (false, vec![], None));

	Ok(())
}

/// A password sent where none is offered is not checked.
///
/// Every guess gets the one answer, however many were made before it.
async fn password_not_offered(services: &Services) -> Result {
	let user = user_id!("@alice:localhost");
	let password = json!({
		"type": "m.login.password",
		"identifier": {"type": "m.id.user", "user": "alice"},
		"password": "wrong-password",
	});

	services
		.users
		.create(user, Some("a-password"), None)
		.await?;

	open(services, "terms", &[&[Terms]], &[]);

	for _ in 0..20 {
		let (worked, completed, refusal) = send(services, "terms", &password).await?;

		assert!(!worked);
		assert_eq!(completed, []);
		assert_eq!(refusal, Some(("M_FORBIDDEN".to_owned(), OUT_OF_ORDER.to_owned())));
	}

	Ok(())
}

fn open(services: &Services, session: &str, flows: &[&[AuthType]], completed: &[AuthType]) {
	let flows = flows
		.iter()
		.map(|stages| AuthFlow::new(stages.to_vec()))
		.collect();

	let info = UiaaInfo {
		flows,
		completed: completed.to_vec(),
		session: Some(session.to_owned()),
		..Default::default()
	};

	services.uiaa.update_uiaa_session(
		user_id!("@alice:localhost"),
		device_id!("ALICEDEVICE"),
		session,
		Some(&info),
	);
}

async fn send(services: &Services, session: &str, auth: &Value) -> Result<Answer> {
	let auth = auth_data(session, auth)?;
	let info = UiaaInfo::default();

	services
		.uiaa
		.try_auth(
			user_id!("@alice:localhost"),
			device_id!("ALICEDEVICE"),
			&auth,
			&info,
			Some(CLIENT),
		)
		.await
		.map(readable)
}

fn auth_data(session: &str, auth: &Value) -> Result<AuthData> {
	let auth = with_session(auth.clone(), session);

	from_value(auth).map_err(Into::into)
}

fn with_session(mut auth: Value, session: &str) -> Value {
	auth["session"] = session.into();
	auth
}

fn readable((worked, info): (bool, UiaaInfo)) -> Answer {
	let refusal = info
		.auth_error
		.map(|error| (error.kind.errcode().to_string(), error.message));

	(worked, info.completed, refusal)
}

fn proof(sid: &str) -> Value {
	json!({
		"type": "m.login.email.identity",
		"threepid_creds": {"sid": sid, "client_secret": SECRET},
	})
}

async fn uses(services: &Services) -> Result<u64> {
	match services
		.registration_tokens
		.get_token_info(TOKEN)
		.await?
	{
		| TokenInfo::Database(info) => Ok(info.uses),
		| TokenInfo::Config => Err!("the token is not a configured one"),
	}
}

async fn validated(services: &Services, address: &str) -> Result<String> {
	let pending = services
		.threepid
		.create_or_reuse_pending(SECRET, Medium::Email, address, 1, Duration::from_mins(10))
		.await?;

	let token = pending
		.token_to_send
		.as_deref()
		.expect("a new proof has a token");

	services
		.threepid
		.validate_pending_token(&pending.sid, SECRET, token)
		.await?;

	Ok(pending.sid)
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
