//! The answers of the alias routes when the bridge that claims the alias is
//! stopped.
//!
//! A lookup and a join both wait for its attempts.

use futures::future::join;
use reqwest::{Method, StatusCode};
use serde_json::json;
use tuwunel_core::{Result, implement, ruma::api::appservice::Registration};

use super::{bridge::Bridge, host::Host, plain_stub::loopback, refused::refused};

const GONE_TOKEN: &str = "appservice-queries-gone-bridge-as-token";

/// An alias whose bridge is down is not reported as unknown.
///
/// The bridge may have a room for it, so the client is told of a gateway error.
#[implement(Host, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn a_stopped_bridge_is_a_bad_gateway(&self) -> Result {
	let gone = Bridge {
		id: "gone",
		token: GONE_TOKEN,
		sender_localpart: "_gone_bot",
		users: None,
		aliases: Some("#_gone_.*"),
	};

	// The listener is dropped, so its port refuses every connection.
	let (_, origin) = loopback()?;
	let exclusive = true;
	let registration = Registration {
		url: Some(origin),
		..gone.registration(exclusive)
	};

	self.services
		.appservice
		.register_appservice(registration)
		.await?;

	let alias = format!("%23_gone_room:{}", self.services.globals.server_name());
	let ask = async |method, path: &str| {
		let url = self.client.url(&format!("{path}/{alias}"));

		self.client
			.request(method, &url, &json!({}))
			.await
	};

	let lookup = ask(Method::GET, "directory/room");
	let join_alias = ask(Method::POST, "join");
	let (lookup, joined) = join(lookup, join_alias).await;

	refused(lookup?, StatusCode::BAD_GATEWAY, "M_CONNECTION_FAILED").await?;
	refused(joined?, StatusCode::BAD_GATEWAY, "M_CONNECTION_FAILED")
		.await
		.map(drop)
}
