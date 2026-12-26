//! What the OAuth pages and endpoints answer to a request they refuse.
//!
//! A page keeps the browser and offers a link back to an application it can
//! trust the address of. An endpoint answers its client in JSON.

#![cfg(test)]
#![cfg(feature = "oidc")]

use std::time::Duration;

use reqwest::{Client, Response, redirect::Policy};
use serde_json::{Value, from_value, json};
use tuwunel_core::{Result, implement, ruma::OwnedUserId};
use tuwunel_service::Services;

use self::{client::register_account, errors::errors, fixture::boot, polling::polling};

#[expect(
	dead_code,
	reason = "Only registration is used from the client harness."
)]
mod client;

#[path = "oidc_refusals/errors.rs"]
mod errors;

mod fixture;

#[path = "oidc_refusals/polling.rs"]
mod polling;

struct Site<'a> {
	services: &'a Services,
	base: &'a str,
	client: Client,
	user: OwnedUserId,
}

const API: &str = "urn:matrix:client:api:*";
const REDIRECT: &str = "https://app.example/callback?existing=a%26b";

const OPTIONS: [&str; 7] = [
	"logging.enable=false",
	"well_known.client=\"https://localhost\"",
	"registration.enable=true",
	"registration.yes_i_am_very_very_sure_i_want_an_open_registration_server_prone_to_abuse=true",
	"authentication.oidc.native_auth=true",
	"authentication.oidc.require_client_approval=true",
	"authentication.oidc.rc_per_second=0",
];

#[test]
fn oidc_refusals() -> Result { boot("oidc-refusals", OPTIONS, exercise) }

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	let user = register_account(services, "refused", "refused-password").await?;
	let client = Client::builder()
		.redirect(Policy::none())
		.timeout(Duration::from_secs(10))
		.build()?;

	let site = Site { services, base, client, user };

	errors(&site).await?;
	polling(&site).await
}

#[implement(Site, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn register_app(&self) -> Result<String> {
	self.register(json!({ "redirect_uris": [REDIRECT] }))
		.await
}

#[implement(Site, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn register(&self, metadata: Value) -> Result<String> {
	self.services
		.oauth
		.get_server()?
		.register_client(from_value(metadata)?)
		.await
		.map(|registration| registration.client_id)
}

#[implement(Site, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn post(&self, page: &str, form: &[(&str, &str)]) -> Result<Response> {
	self.client
		.post(self.page(page))
		.form(form)
		.send()
		.await
		.map_err(Into::into)
}

#[implement(Site, params = "<'_>")]
fn page(&self, page: &str) -> String { format!("{}/_tuwunel/oidc/{page}", self.base) }
