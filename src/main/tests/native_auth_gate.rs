#![cfg(test)]

use std::future::ready;

use tuwunel_core::{Err, Result};
use tuwunel_service::Services;

use self::maintain::maintain;

#[path = "fixture/maintain.rs"]
mod maintain;

/// Without an `identity_provider` and without native auth, `well_known.client`
/// alone must not bring up the OIDC server.
#[test]
fn oidc_absent_without_idp_or_native() -> Result {
	let exercise = |services: &Services| {
		ready(match services.oauth.get_server() {
			| Ok(_) => Err!("OIDC server must not start from well_known.client alone"),
			| Err(_) => Ok(()),
		})
	};

	maintain("native-gate", ["well_known.client=\"https://localhost\""], exercise)
}
