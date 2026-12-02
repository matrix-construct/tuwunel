//! A federation origin a test plays.
//!
//! The origin has a fresh signing key, and a loopback stub serves its public
//! half, so the server under test can check the origin's signed requests. A
//! binary declaring this module also declares `server_keys` and `stub`.

use std::{net::TcpListener, sync::Arc};

use axum::{Json, Router, extract::State, routing::get};
use tuwunel_core::{
	Result,
	ruma::{CanonicalJsonObject, OwnedServerName, ServerName, signatures::Ed25519KeyPair},
};
use tuwunel_service::Services;

use super::{
	server_keys::{key_document, key_pair},
	stub::{Stub, serve},
};

/// Options a boot needs for the server under test to fetch an origin's key.
///
/// Each stub serves its key over loopback under the test certificate, and no
/// notary is asked.
pub(crate) const OPTIONS: [&str; 3] = [
	"network.http.allow_invalid_tls_certificates=true",
	"network.http.ip_range_denylist=[]",
	"federation.keys.trusted_servers=[]",
];

/// An origin's name and signing key, and the stub serving the key.
///
/// The name is the stub's loopback address, where the server under test
/// fetches the key. Dropping the stub stops it.
pub(crate) struct Origin {
	pub(crate) name: OwnedServerName,
	pub(crate) key: Ed25519KeyPair,
	pub(crate) stub: Stub,
}

/// Starts a new origin under a fresh key pair.
///
/// The caller signs the origin's requests with the returned key pair, and the
/// stub serves the key document publishing its public half.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn origin(services: &Services) -> Result<Origin> {
	let listener = TcpListener::bind(("127.0.0.1", 0))?;
	let name = ServerName::parse(listener.local_addr()?.to_string())?;
	let key = key_pair("origin")?;
	let document = Arc::new(key_document(&name, &key)?);
	let app = Router::new()
		.route("/_matrix/key/v2/server", get(server_keys))
		.with_state(document);

	let stub = serve(services, listener, app).await?;

	Ok(Origin { name, key, stub })
}

async fn server_keys(
	State(document): State<Arc<CanonicalJsonObject>>,
) -> Json<CanonicalJsonObject> {
	Json(CanonicalJsonObject::clone(&document))
}
