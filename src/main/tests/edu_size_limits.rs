#![cfg(test)]

use std::{iter::repeat_with, pin::pin};

use futures::{
	StreamExt, TryStreamExt,
	future::{join_all, ready},
};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use tuwunel_core::{
	Err, Result,
	ruma::{OwnedDeviceId, UserId, api::error::ErrorKind},
};
use tuwunel_service::{Services, users::NewDevice};

use self::{
	client::{Client, register},
	fixture::boot,
	overlap::overlapped,
	to_device::stored,
};

#[expect(
	dead_code,
	reason = "Only registration and request helpers are shared with the client API harness."
)]
mod client;

mod fixture;

#[path = "fixture/overlap.rs"]
mod overlap;

#[path = "fixture/to_device.rs"]
mod to_device;

#[path = "fixture/wait.rs"]
mod wait;

const TOKEN: &str = "edu-size-limits-test-access-token";

const MAS_SECRET: &str = "edu-size-limits-test-mas-secret";

const PEER_USER: &str = "@peer:127.0.0.1:1";

/// Payloads that other servers receive inside an EDU stay within Synapse's
/// limits.
///
/// A to-device message's content is capped at 64 KiB and device IDs, chosen or
/// addressed, at 512 bytes, so no local user can make an EDU that a peer
/// refuses and that would then ride along with every later transaction. A
/// message within them to a local device that does not exist is answered alike
/// and stores nothing. Content that cannot be signed is refused when it is for
/// another server. Overlapping copies of one request to an existing device
/// deliver its message once.
#[test]
fn edu_size_limits() -> Result {
	let options = [
		"registration.enable=true",
		"registration.\
		 yes_i_am_very_very_sure_i_want_an_open_registration_server_prone_to_abuse=true",
		&format!("authentication.mas_secret=\"{MAS_SECRET}\""),
	];

	boot("edu-size-limits", options, exercise)
}

async fn exercise(services: &Services, base: &str) -> Result {
	let user_id = register(services, "sender", TOKEN).await?;
	let client = Client { services, base, token: TOKEN };

	let (ok, refused) = (StatusCode::OK, StatusCode::PAYLOAD_TOO_LARGE);
	let all = "*";
	let fits = "d".repeat(512);
	let too_long = "d".repeat(513);

	assert_eq!(send_to_device(&client, &user_id, all, 65_536).await?, ok);
	assert_eq!(send_to_device(&client, &user_id, all, 65_537).await?, refused);
	assert_eq!(send_to_device(&client, &user_id, &fits, 16).await?, ok);
	assert_eq!(stored(services, &user_id, fits.as_str().into()).await, 0, "no such device yet");
	assert_eq!(send_to_device(&client, &user_id, &too_long, 17).await?, refused);

	let create = async |len: usize| {
		let device_id = OwnedDeviceId::from("d".repeat(len));

		let new_device = NewDevice {
			device_id: Some(&device_id),
			..Default::default()
		};

		services
			.users
			.create_device(&user_id, new_device)
			.await
	};

	create(512).await?;

	assert_eq!(send_to_device(&client, &user_id, &fits, 18).await?, ok);
	assert_eq!(stored(services, &user_id, fits.as_str().into()).await, 1, "the device exists");

	let nobody = UserId::parse(format!("@nobody:{}", user_id.server_name()))?;

	assert_eq!(send_to_device(&client, &nobody, "DEVICE", 19).await?, ok);
	assert_eq!(stored(services, &nobody, "DEVICE".into()).await, 0, "no such account");

	assert_overlap_delivers_once(&client, &user_id).await?;
	assert_remote_content_is_signable(&client, &user_id).await?;

	let error = create(513)
		.await
		.expect_err("a 513-byte device ID is refused");

	assert_eq!(error.kind(), ErrorKind::InvalidParam);

	assert_registration_keeps_name(services, base).await?;
	assert_sync_keeps_devices(services, base, &user_id).await
}

/// Copies of one request deliver its message once, however they overlap.
///
/// The transaction stays locked from the lookup to the record, so the first copy
/// delivers and the others are answered from its record.
#[tracing::instrument(level = "debug", skip_all)]
async fn assert_overlap_delivers_once(client: &Client<'_>, user_id: &UserId) -> Result {
	let Client { services, token, .. } = client;
	let (_, device_id, _) = services.users.find_from_token(token).await?;
	let before = stored(services, user_id, &device_id).await;
	let copy = || send_to_device(client, user_id, device_id.as_str(), 20);
	let copies = pin!(join_all(repeat_with(copy).take(8)));
	let held = services.transaction_ids.lock("20".into()).await;

	let Some(statuses) = overlapped(services, copies, held).await else {
		return Err!("the copies did not wait for their transaction");
	};

	let statuses: Vec<_> = statuses.into_iter().collect::<Result<_>>()?;

	assert_eq!(statuses, [StatusCode::OK; 8]);
	assert_eq!(stored(services, user_id, &device_id).await, before.saturating_add(1));

	Ok(())
}

/// A message for another server is refused when it cannot be signed.
///
/// Signing needs canonical JSON, without a fraction or an integer past
/// 2^53 - 1, and a transaction holds content of up to 121 levels. A refused
/// request delivers nothing, to local devices either, and is refused again when
/// repeated. A request for local devices alone needs no signing check.
#[tracing::instrument(level = "debug", skip_all)]
async fn assert_remote_content_is_signable(client: &Client<'_>, user_id: &UserId) -> Result {
	let Client { services, token, .. } = client;
	let (_, device_id, _) = services.users.find_from_token(token).await?;
	let n = |n: Value| json!({ "n": n });
	let nested = |levels: usize| {
		let wraps = 1..levels;

		wraps.fold(json!({}), |inner, _| n(inner))
	};

	let local = |content: Value| json!({ user_id: { &device_id: content } });
	let remote = |content: Value| json!({ PEER_USER: { "DEVICE": content } });
	let both = |ours: Value, theirs: Value| json!({ user_id: { &device_id: ours }, PEER_USER: { "DEVICE": theirs } });

	// The one that can be signed is built first.
	let peers = json!({
		"@first:127.0.0.1:1": { "DEVICE": n(json!(1)) },
		PEER_USER: { "DEVICE": n(json!(1.5)) },
	});

	let refused = Some("M_BAD_JSON");
	let cases = [
		("fraction", remote(n(json!(1.5))), refused, 0),
		("integer", remote(n(json!(9_007_199_254_740_992_u64))), refused, 0),
		("largest", remote(n(json!(9_007_199_254_740_991_u64))), None, 0),
		("deepest", remote(nested(121)), None, 0),
		("deeper", remote(nested(122)), refused, 0),
		("local", local(n(json!(1.5))), None, 1),
		("both", both(n(json!(1.5)), n(json!(1))), None, 1),
		("mixed", both(n(json!(1)), n(json!(1.5))), refused, 0),
		("peers", peers, refused, 0),
	];

	for (case, messages, errcode, arrived) in cases {
		let before = stored(services, user_id, &device_id).await;
		let first = put_messages(client, case, &messages).await?;
		let second = put_messages(client, case, &messages).await?;
		let after = stored(services, user_id, &device_id).await;
		let is_sent = errcode.is_none() && case != "local";

		let status = errcode.map_or(StatusCode::OK, |_| StatusCode::BAD_REQUEST);
		let expected = (status, errcode.map(ToOwned::to_owned));

		assert_eq!(first, expected, "{case}");
		assert_eq!(second, expected, "{case} again");
		assert_eq!(after.saturating_sub(before), arrived, "{case}: local messages");
		assert_eq!(is_queued(services, case).await?, is_sent, "{case}: queued for the peer");
	}

	let changed = put_messages(client, "both", &remote(n(json!(1.5)))).await?;

	assert_eq!(
		changed,
		(StatusCode::OK, None),
		"a recorded transaction is answered from its record"
	);

	Ok(())
}

/// Sends messages whose type and transaction ID name the case.
///
/// The status and the reply's error code come back, without a code when the
/// request was accepted.
#[tracing::instrument(level = "debug", skip_all, fields(%case))]
async fn put_messages(
	client: &Client<'_>,
	case: &str,
	messages: &Value,
) -> Result<(StatusCode, Option<String>)> {
	let url = client.url(&format!("sendToDevice/org.example.{case}/{case}"));
	let body = json!({ "messages": messages });
	let response = client.request(Method::PUT, &url, &body).await?;
	let status = response.status();
	let reply: Value = response.json().await?;
	let errcode = reply["errcode"].as_str().map(ToOwned::to_owned);

	Ok((status, errcode))
}

/// Whether the federation queue holds a message of the case, waiting or claimed.
///
/// The peer cannot be reached, so a queued message stays.
#[tracing::instrument(level = "debug", skip_all, fields(%case))]
async fn is_queued(services: &Services, case: &str) -> Result<bool> {
	let kind = format!("org.example.{case}\"");
	let has_kind = |edu: &[u8]| {
		edu.windows(kind.len())
			.any(|part| part == kind.as_bytes())
	};

	let holds = async |map: &str| {
		services.db[map]
			.raw_stream()
			.try_any(|(_, edu)| ready(has_kind(edu)))
			.await
	};

	Ok(holds("servernameevent_data").await? || holds("servercurrentevent_data").await?)
}

/// Send the user's `device` one to-device message whose content is `len` bytes.
///
/// The content pads a ten-byte `{"pad":""}` wrapper, so a `len` below ten sends
/// the ten-byte minimum. `len` also names the transaction, so each call needs
/// its own.
async fn send_to_device(
	client: &Client<'_>,
	user_id: &UserId,
	device: &str,
	len: usize,
) -> Result<StatusCode> {
	let content = json!({ "pad": "x".repeat(len.saturating_sub(10)) });
	let url = client.url(&format!("sendToDevice/m.test/{len}"));
	let body = json!({ "messages": { user_id: { device: content } } });
	let response = client.request(Method::PUT, &url, &body).await?;

	Ok(response.status())
}

/// A registration refused for its device ID leaves the username free.
///
/// The ID is checked before the account is created, so a retry with a valid
/// ID registers the same name.
async fn assert_registration_keeps_name(services: &Services, base: &str) -> Result {
	let client = Client { services, base, token: "" };
	let url = client.url("register");
	let attempt = async |len: usize| {
		let body = json!({"username": "late", "password": "late-password",
			"device_id": "d".repeat(len), "auth": {"type": "m.login.dummy"}});

		client.post_url(&url, &body).await
	};

	assert_eq!(attempt(513).await?.status(), StatusCode::BAD_REQUEST);
	assert_eq!(attempt(512).await?.status(), StatusCode::OK);

	Ok(())
}

/// A MAS device sync refused for one addition changes no device.
///
/// Every addition is checked before any removal, so the user keeps its devices
/// and gains none of those asked for.
async fn assert_sync_keeps_devices(services: &Services, base: &str, user_id: &UserId) -> Result {
	let mas = Client { services, base, token: MAS_SECRET };
	let url = format!("{base}/_synapse/mas/sync_devices");
	let body = json!({"localpart": user_id.localpart(), "devices": ["NEW", "d".repeat(513)]});
	let devices = async || -> Vec<OwnedDeviceId> {
		services
			.users
			.all_device_ids(user_id)
			.map(ToOwned::to_owned)
			.collect()
			.await
	};

	let before = devices().await;
	let status = mas.post_url(&url, &body).await?.status();

	assert_eq!(status, StatusCode::BAD_REQUEST);
	assert_eq!(devices().await, before);

	Ok(())
}
