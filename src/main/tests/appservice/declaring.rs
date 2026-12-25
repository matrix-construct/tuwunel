//! A stand-in bridge that declares third-party protocols.
//!
//! It stands apart from the appservice harness, so only the binaries that ask
//! bridges about their networks compile it. A binary declaring it by path also
//! declares `bridge` and `plain_stub`.

use axum::Router;
use tuwunel_core::{Result, ruma::api::appservice::Registration};
use tuwunel_service::Services;

use super::{
	bridge::Bridge,
	plain_stub::{Stub, loopback, serve},
};

/// Registers the bridge under the protocols it declares and serves its app.
///
/// Its namespaces are shared, so several bridges may claim one name. The app
/// answers until the caller drops the returned set.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn declare(
	services: &Services,
	bridge: &Bridge<'_>,
	protocols: &[&str],
	app: Router,
) -> Result<Stub> {
	let (listener, origin) = loopback()?;
	let exclusive = false;
	let protocols = protocols
		.iter()
		.copied()
		.map(ToOwned::to_owned)
		.collect();

	let registration = Registration {
		url: Some(origin),
		protocols: Some(protocols),
		..bridge.registration(exclusive)
	};

	services
		.appservice
		.register_appservice(registration)
		.await?;

	serve(services, listener, app)
}
