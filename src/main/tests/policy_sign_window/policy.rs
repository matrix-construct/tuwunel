//! A room policy server the signing-window tests control.
//!
//! A test can hold a signing request open, or refuse one, while it watches
//! what the server under test stores and delivers.

use std::{
	io,
	net::TcpListener,
	path::PathBuf,
	sync::{
		Arc, Mutex,
		atomic::{AtomicUsize, Ordering},
	},
};

use axum::{
	Json, Router,
	body::Bytes,
	extract::State,
	http::{HeaderMap, Request, StatusCode, Uri, header::AUTHORIZATION},
	routing::{get, post, put},
};
use axum_server::{from_tcp_rustls, tls_rustls::RustlsConfig};
use futures::future::pending;
use reqwest::Method;
use serde_json::{Value, from_slice, json};
use tokio::{sync::Notify, task::JoinSet};
use tuwunel_core::{
	Err, Result, implement,
	ruma::{
		CanonicalJsonObject, OwnedEventId, OwnedRoomId, OwnedServerName, RoomId, RoomVersionId,
		api::federation::authentication::XMatrix,
		canonical_json::redact,
		signatures::{
			Ed25519KeyPair, KeyPair, PublicKeyMap, to_canonical_json_string_for_signing,
		},
	},
};
use tuwunel_matrix::room_version::rules;
use tuwunel_service::Services;

use super::{
	exchange::{accept, carried, invite_answer},
	field,
	server_keys::{key_document, key_pair},
};

const CERTIFICATE: &str = "../../nix/pkgs/complement/certificate.crt";
const PRIVATE_KEY: &str = "../../nix/pkgs/complement/private_key.key";
pub(crate) const KEY_ID: &str = "ed25519:policy_server";

/// A room policy server whose answers the test controls.
///
/// It signs every event it is asked about, except that it parks the next request
/// about one room until the test releases it and refuses every request about
/// another. It records each event it is asked about and each event delivered
/// to it, and counts the requests that carry this server's X-Matrix signature.
/// It also countersigns an invite to one of its users, as the invitee's server.
pub(crate) struct Policy {
	pub(crate) name: OwnedServerName,
	pub(crate) key: Ed25519KeyPair,
	pub(crate) server_key: Ed25519KeyPair,
	keys: CanonicalJsonObject,
	pub(crate) room_version: RoomVersionId,
	origin: OwnedServerName,
	origin_keys: PublicKeyMap,
	mode: Mode,
	park: Mutex<Option<OwnedRoomId>>,
	refuse: Mutex<Option<OwnedRoomId>>,
	pub(crate) arrived: Notify,
	pub(crate) release: Notify,
	pub(crate) seen: Mutex<Vec<CanonicalJsonObject>>,
	pub(crate) delivered: Mutex<Vec<OwnedEventId>>,
	authorized: AtomicUsize,
}

/// Whether the policy server answers signing requests at all.
///
/// One that never answers lets a boot reach its policy server request timeout.
#[derive(Clone, Copy)]
pub(crate) enum Mode {
	/// It answers each request as the test steers it.
	Answer,

	/// It never answers.
	Stall,
}

/// The task serving a policy server.
///
/// Dropping the set aborts the task, so the stub stops with the exercise that
/// holds it.
pub(crate) type Stub = JoinSet<io::Result<()>>;

/// Serves a policy server on the listener, answering as `name`.
///
/// It holds each signing request to this server's X-Matrix signature, serves
/// its own key document so that it can relay events here, and countersigns
/// invites. Dropping the returned set stops it.
pub(crate) async fn serve(
	services: &Services,
	listener: TcpListener,
	name: OwnedServerName,
	mode: Mode,
) -> Result<(Arc<Policy>, Stub)> {
	let key = key_pair("policy_server")?;
	// MSC4284: the server key is apart from the policy key, so neither passes for the other.
	let server_key = key_pair("stub")?;
	let (key_id, verify_key) = services.server_keys.active_verify_key();
	let origin = services.globals.server_name().to_owned();
	let origin_keys: PublicKeyMap =
		[(origin.to_string(), [(key_id.to_string(), verify_key.key.clone())].into())].into();

	let room_version = services
		.server
		.config
		.rooms
		.default_version
		.clone();

	let policy = Arc::new(Policy {
		keys: key_document(&name, &server_key)?,
		name,
		key,
		server_key,
		room_version,
		origin,
		origin_keys,
		mode,
		park: Mutex::default(),
		refuse: Mutex::default(),
		arrived: Notify::new(),
		release: Notify::new(),
		seen: Mutex::default(),
		delivered: Mutex::default(),
		authorized: AtomicUsize::default(),
	});

	listener.set_nonblocking(true)?;

	let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
	let config =
		RustlsConfig::from_pem_file(manifest.join(CERTIFICATE), manifest.join(PRIVATE_KEY))
			.await?;

	let app = Router::new()
		.route("/_matrix/policy/v1/sign", post(sign))
		.route("/_matrix/key/v2/server", get(server_keys))
		.route("/_matrix/federation/v2/invite/{*rest}", put(countersign))
		.route("/_matrix/federation/v1/send/{txn_id}", put(deliver))
		.fallback(accept)
		.with_state(policy.clone());

	let remote = from_tcp_rustls(listener, config)?.serve(app.into_make_service());
	let mut stub = Stub::new(); // The set aborts the stub when the exercise drops it.

	stub.spawn_on(remote, services.server.runtime());

	Ok((policy, stub))
}

#[implement(Policy)]
pub(crate) fn park(&self, room_id: &RoomId) {
	*self.park.lock().expect("parked room") = Some(room_id.to_owned());
}

#[implement(Policy)]
pub(crate) fn refuse(&self, room_id: &RoomId) {
	*self.refuse.lock().expect("refused room") = Some(room_id.to_owned());
}

/// Signs the event, unless its room is the one to park or to refuse.
///
/// A request without this server's X-Matrix signature is refused as
/// unauthorized, a parked request waits for the test's release before it is
/// answered, and a stalled policy server never answers.
async fn sign(
	State(policy): State<Arc<Policy>>,
	method: Method,
	uri: Uri,
	headers: HeaderMap,
	body: Bytes,
) -> (StatusCode, Json<Value>) {
	let event: CanonicalJsonObject = from_slice(&body).expect("the request body is an event");

	let room_id = field(&event, "room_id").map(ToOwned::to_owned);
	let in_room = |room: &OwnedRoomId| Some(room.as_str()) == room_id.as_deref();

	policy
		.seen
		.lock()
		.expect("seen events")
		.push(event.clone());

	if !policy.authorizes(method, uri, &headers, &body) {
		let error = json!({ "errcode": "M_UNAUTHORIZED", "error": "Bad X-Matrix signature." });

		return (StatusCode::UNAUTHORIZED, Json(error));
	}

	policy.authorized.fetch_add(1, Ordering::Relaxed);

	if matches!(policy.mode, Mode::Stall) {
		return pending().await;
	}

	let parked = policy
		.park
		.lock()
		.expect("parked room")
		.take_if(|room| in_room(room))
		.is_some();

	if parked {
		policy.arrived.notify_one();
		policy.release.notified().await;
	}

	let refused = policy
		.refuse
		.lock()
		.expect("refused room")
		.as_ref()
		.is_some_and(in_room);

	if refused {
		let error = json!({ "errcode": "M_FORBIDDEN", "error": "Refused by the policy." });

		return (StatusCode::BAD_REQUEST, Json(error));
	}

	let rules = rules(&policy.room_version).expect("a supported room version");
	let redacted = redact(event, &rules.redaction, None).expect("a redactable event");
	let canonical = to_canonical_json_string_for_signing(&redacted).expect("a canonical event");
	let signature = policy.key.sign(canonical.as_bytes()).base64();
	let name = policy.name.as_str();

	(StatusCode::OK, Json(json!({ name: { KEY_ID: signature } })))
}

/// Whether a request carries this server's X-Matrix signature, addressed to the
/// policy server.
///
/// It stands in for the check a policy server makes before it answers: the
/// origin must be this server, the destination the policy server, and the
/// signature must verify under this server's key.
#[implement(Policy)]
fn authorizes(&self, method: Method, uri: Uri, headers: &HeaderMap, body: &[u8]) -> bool {
	let Some(xmatrix) = headers
		.get(AUTHORIZATION)
		.and_then(|value| XMatrix::try_from(value).ok())
	else {
		return false;
	};

	let Ok(request) = Request::builder()
		.method(method)
		.uri(uri)
		.body(body)
	else {
		return false;
	};

	xmatrix.origin == self.origin
		&& xmatrix.destination.as_ref().eq(&Some(&self.name))
		&& xmatrix
			.verify_http_request(&request, &self.name, &self.origin_keys)
			.is_ok()
}

/// Fails unless every signing request carried this server's X-Matrix signature.
///
/// A request failing the check was refused, so a case that passed anyway
/// would otherwise hide it.
#[implement(Policy)]
pub(crate) fn all_authorized(&self) -> Result {
	let seen = self.seen.lock().expect("seen events").len();
	let authorized = self.authorized.load(Ordering::Relaxed);

	if seen == 0 || authorized != seen {
		return Err!("{authorized} of {seen} signing requests carried this server's signature");
	}

	Ok(())
}

/// Serves the policy server's key document.
///
/// This server fetches it to check the transactions the policy server relays.
async fn server_keys(State(policy): State<Arc<Policy>>) -> Json<CanonicalJsonObject> {
	Json(policy.keys.clone())
}

async fn countersign(
	State(policy): State<Arc<Policy>>,
	body: Bytes,
) -> (StatusCode, Json<Value>) {
	invite_answer(&body, &policy.name, &[&policy.server_key])
}

async fn deliver(State(policy): State<Arc<Policy>>, body: Bytes) -> Json<Value> {
	policy
		.delivered
		.lock()
		.expect("delivered events")
		.extend(carried(&body, &policy.room_version).map(|(event_id, _)| event_id));

	accept().await
}
