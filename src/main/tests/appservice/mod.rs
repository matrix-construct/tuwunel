//! Appservice registration shared by the server-booting tests that opt in.
//!
//! A test registers its appservice straight through the appservice service, so
//! the token it names authenticates from the next request without a config
//! reload.

mod bridge;

use tuwunel_core::Result;
use tuwunel_service::Services;

pub(crate) use self::bridge::Bridge;

/// Register an appservice directly with the running server.
///
/// Every namespace it claims is exclusive. It claims no rooms and has no URL,
/// since no test here sends it a transaction.
pub(crate) async fn register_appservice(services: &Services, bridge: &Bridge<'_>) -> Result {
	register_appservice_with_exclusivity(services, bridge, true).await
}

/// Register an appservice as `register_appservice` does, choosing whether the
/// namespaces it claims are exclusive.
///
/// A shared namespace leaves its free names available to the appservice itself,
/// where an exclusive one answers even its owner that the name is reserved.
pub(crate) async fn register_appservice_with_exclusivity(
	services: &Services,
	bridge: &Bridge<'_>,
	exclusive: bool,
) -> Result {
	services
		.appservice
		.register_appservice(bridge.registration(exclusive))
		.await
}
