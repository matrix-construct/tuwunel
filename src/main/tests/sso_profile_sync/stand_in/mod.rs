//! The identity provider the profile refresh tests sign in at.
//!
//! It serves discovery, token, userinfo, pictures and picture redirects on the
//! provider's origin, and pictures and picture redirects on a second loopback
//! origin, reporting for each subject the claims the exercise last set.

mod discover;
mod picture;
mod redirect;
mod token;
mod userinfo;

use std::{
	collections::BTreeMap,
	net::TcpListener,
	sync::{Arc, Mutex},
};

use axum::{
	Router,
	extract::State,
	routing::{get, post},
};
use axum_server::from_tcp;
use futures::future::try_join;
use tuwunel_core::{Err, Result, implement};

use self::{
	discover::discover, picture::picture, redirect::redirect, token::token, userinfo::userinfo,
};

type Subjects = BTreeMap<String, Claims>;
type Pictures = BTreeMap<String, Vec<u8>>;
type Fetches = BTreeMap<String, usize>;
type Redirects = BTreeMap<String, String>;
type Shared = State<Arc<StandIn>>;

/// What the stand-in serves, changed by the exercise between sign-ins.
///
/// Each picture key counts its requests on either origin, so a test tells a
/// fetch the server never made from one it made and discarded.
#[derive(Default)]
pub(crate) struct StandIn {
	/// The provider's own origin.
	pub(crate) issuer: String,

	/// Another loopback origin, which serves pictures only.
	pub(crate) elsewhere: String,

	claims: Mutex<Subjects>,
	pictures: Mutex<Pictures>,
	fetches: Mutex<Fetches>,
	redirects: Mutex<Redirects>,
}

/// The claims of one subject beyond `sub`.
///
/// An unset name or picture is left out of the userinfo response altogether.
#[derive(Clone, Default)]
pub(crate) struct Claims {
	/// The `preferred_username`; the subject itself when unset.
	pub(crate) username: Option<String>,
	pub(crate) name: Option<String>,
	pub(crate) picture: Option<String>,
}

/// Serve the stand-in until the test is done.
///
/// A callback's code is `sub.nonce`. The token endpoint returns `sub` as the
/// access token with an ID token answering the nonce, and userinfo reports
/// the claims last set for `sub`. Serving stops only on failure.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn serve_provider(
	listener: TcpListener,
	elsewhere: TcpListener,
	stand_in: Arc<StandIn>,
) -> Result {
	let provider = Router::new()
		.route("/.well-known/openid-configuration", get(discover))
		.route("/token", post(token))
		.route("/userinfo", get(userinfo))
		.route("/picture/{key}", get(picture))
		.route("/redirect/{key}", get(redirect))
		.with_state(Arc::clone(&stand_in));

	let pictures = Router::new()
		.route("/picture/{key}", get(picture))
		.route("/redirect/{key}", get(redirect))
		.with_state(stand_in);

	let provider = from_tcp(listener)?.serve(provider.into_make_service());
	let pictures = from_tcp(elsewhere)?.serve(pictures.into_make_service());

	try_join(provider, pictures).await?;

	Err!("the identity provider stand-in stopped serving")
}

/// Stand in for a provider at `issuer`, serving pictures at `elsewhere` too.
///
/// It starts with no claims and no pictures, so userinfo reports each subject
/// as its own `preferred_username` with no other claim, and every picture path
/// answers 404.
#[implement(StandIn)]
pub(crate) fn new(issuer: String, elsewhere: String) -> Self {
	Self { issuer, elsewhere, ..Default::default() }
}

/// Report `name` and `picture` for `sub`.
///
/// The username stays unset, so userinfo reports the subject as its
/// `preferred_username`.
#[implement(StandIn)]
pub(crate) fn claim(&self, sub: &str, name: Option<&str>, picture: Option<String>) {
	let claims = Claims {
		name: name.map(ToOwned::to_owned),
		picture,
		..Default::default()
	};

	self.claim_as(sub, claims);
}

#[implement(StandIn)]
pub(crate) fn claim_as(&self, sub: &str, claims: Claims) {
	self.claims
		.lock()
		.expect("claims")
		.insert(sub.to_owned(), claims);
}

/// Serve `bytes` at picture `key`, returning its URL on the provider's origin.
///
/// The other origin serves the same bytes at the same path.
#[implement(StandIn)]
pub(crate) fn serve(&self, key: &str, bytes: &[u8]) -> String {
	self.pictures
		.lock()
		.expect("pictures")
		.insert(key.to_owned(), bytes.to_vec());

	format!("{}/picture/{key}", self.issuer)
}

/// Redirect `key` on the provider's origin to `target`, returning the URL that
/// redirects.
///
/// The route answers 307 with `target` as its location and picture `key`'s
/// bytes, if any, as an image body; redirecting the same key again replaces
/// the target. The other origin serves the same redirect at the same path.
#[implement(StandIn)]
pub(crate) fn redirect(&self, key: &str, target: String) -> String {
	self.redirects
		.lock()
		.expect("redirects")
		.insert(key.to_owned(), target);

	format!("{}/redirect/{key}", self.issuer)
}

#[implement(StandIn)]
pub(crate) fn fetched(&self, key: &str) -> usize {
	self.fetches
		.lock()
		.expect("fetch counts")
		.get(key)
		.copied()
		.unwrap_or(0)
}
