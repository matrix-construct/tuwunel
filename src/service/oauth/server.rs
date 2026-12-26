mod auth;
mod client;
mod device;
mod jwk;
mod signing_key;
#[cfg(test)]
mod tests;
mod token;

use std::{
	fmt::{Debug, Formatter, Result as FmtResult},
	sync::Arc,
};

use serde_json::Value as JsonValue;
use tuwunel_core::{Err, Result, debug_info, debug_warn, err, implement, utils::MutexMap, warn};
use tuwunel_database::Map;
use url::{ParseError, Url};

pub use self::{
	auth::{AUTH_REQUEST_LIFETIME, AuthCodeSession, AuthRequest},
	client::{
		ClientRegistration, DEVICE_CODE_GRANT, DcrRequest, KNOWN_GRANT_TYPES,
		KNOWN_RESPONSE_TYPES,
	},
	device::{
		ApprovedDeviceGrant, DEVICE_GRANT_INTERVAL_SECS, DEVICE_GRANT_LIFETIME, DeviceGrant,
		DeviceGrantPoll, DeviceGrantStatus, format_user_code,
	},
	token::IdTokenClaims,
};
use self::{
	jwk::init_jwk,
	signing_key::{SigningKey, init_signing_key},
};
use crate::{services::OnceServices, users::LoginTokenPurpose};

pub struct Server {
	services: Arc<OnceServices>,
	db: Data,
	jwk: JsonValue,
	key: SigningKey,

	/// Serializes the read-check-consume of a device grant by its `device_code`
	/// so concurrent polls of one approved grant cannot each mint a device.
	device_locks: MutexMap<String, ()>,

	/// Serializes selection, claim and completion of one authorization request
	/// by its id, holding one entry per request with a holder in flight.
	auth_request_locks: MutexMap<String, ()>,

	/// Serializes code consumption, retaining one entry per code with active contenders.
	auth_code_locks: MutexMap<AuthCode, ()>,
}

/// One of the server's own pages that a provider sign-in returns to.
///
/// The OIDC URL builders and the legacy SSO callback's decision to skip its
/// confirmation page both take the pages' paths from here.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReturnPage {
	/// Completes an authorization request.
	Complete,

	/// Carries out an action of the account page.
	Account,

	/// Approves a device grant.
	Device,
}

#[derive(Clone, Eq, Hash, PartialEq)]
struct AuthCode(String);

struct Data {
	oidc_signingkey: Arc<Map>,
	oidcclientid_registration: Arc<Map>,
	oidccode_authsession: Arc<Map>,
	oidcdevicecode_devicegrant: Arc<Map>,
	oidcusercode_devicecode: Arc<Map>,
	oidcreqid_authrequest: Arc<Map>,
}

impl Debug for AuthCode {
	fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult { f.write_str("[redacted]") }
}

impl Server {
	pub(super) fn build(args: &crate::Args<'_>) -> Result<Option<Self>> {
		if !Self::can_build(args) {
			return Ok(None);
		}

		let db = Data {
			oidc_signingkey: args.db["oidc_signingkey"].clone(),
			oidcclientid_registration: args.db["oidcclientid_registration"].clone(),
			oidccode_authsession: args.db["oidccode_authsession"].clone(),
			oidcdevicecode_devicegrant: args.db["oidcdevicecode_devicegrant"].clone(),
			oidcusercode_devicecode: args.db["oidcusercode_devicecode"].clone(),
			oidcreqid_authrequest: args.db["oidcreqid_authrequest"].clone(),
		};

		let key = init_signing_key(&db.oidc_signingkey)?;
		debug_info!(
			key = ?key.key_id,
			"Initializing OIDC server for next-gen auth (MSC2965)"
		);

		Ok(Some(Self {
			services: args.services.clone(),
			db,
			jwk: init_jwk(&key.key_der, &key.key_id)?,
			key,
			device_locks: MutexMap::new(),
			auth_request_locks: MutexMap::new(),
			auth_code_locks: MutexMap::new(),
		}))
	}
}

#[implement(Server)]
fn can_build(args: &crate::Args<'_>) -> bool {
	let has_idp = !args.server.config.identity_provider.is_empty();
	let has_cwk = args.server.config.well_known.client.is_some();
	let native = args.server.config.authentication.oidc.native_auth;

	if (has_idp || native) && !has_cwk {
		warn!("OIDC server (Next-gen auth) requires `well_known.client` to be configured.");

		return false;
	}

	if !has_idp && !native {
		debug_warn!(
			"OIDC server (Next-gen auth) requires at least one `identity_provider`, or \
			 `authentication.oidc.native_auth` to be enabled."
		);

		return false;
	}

	true
}

/// Names the server's own return page that `url` addresses, if any.
///
/// The redirect must share the http(s) issuer's origin, and its parsed path
/// must be the issuer's path followed by the page's. Query and fragment take
/// no part: each page reads its own parameters.
#[implement(Server)]
#[must_use]
pub fn return_page(&self, url: &Url) -> Option<ReturnPage> {
	self.services
		.config
		.well_known
		.client
		.as_ref()
		.and_then(|issuer| ReturnPage::matching(issuer, url))
}

#[implement(Server)]
pub fn issuer_url(&self) -> Result<String> {
	self.services
		.config
		.well_known
		.client
		.as_ref()
		.map(|url| {
			let s = url.to_string();

			if s.ends_with('/') { s } else { format!("{s}/") }
		})
		.ok_or_else(|| {
			err!(Config("well_known.client", "well_known.client must be set for OIDC server"))
		})
}

impl ReturnPage {
	const ALL: [Self; 3] = [Self::Complete, Self::Account, Self::Device];

	fn matching(issuer: &Url, url: &Url) -> Option<Self> {
		let base = issuer.path().trim_end_matches('/');
		let path = url.path().strip_prefix(base)?.strip_prefix('/')?;
		let page = Self::ALL
			.into_iter()
			.find(|page| page.path() == path)?;

		let same_origin = matches!(issuer.scheme(), "http" | "https")
			&& issuer.scheme() == url.scheme()
			&& issuer.host_str() == url.host_str()
			&& issuer.port_or_known_default() == url.port_or_known_default();

		same_origin.then_some(page)
	}

	/// The page's address under `issuer`, carrying `params` as its query.
	///
	/// A trailing slash on the issuer is ignored.
	pub fn url<'a, Params>(self, issuer: &str, params: Params) -> Result<Url, ParseError>
	where
		Params: IntoIterator<Item = (&'a str, &'a str)>,
	{
		let base = issuer.trim_end_matches('/');

		Url::parse_with_params(&format!("{base}/{}", self.path()), params)
	}

	/// The page's path under the issuer.
	///
	/// It has no leading slash, and goes beneath any path the issuer carries.
	#[must_use]
	pub const fn path(self) -> &'static str {
		match self {
			| Self::Complete => "_tuwunel/oidc/_complete",
			| Self::Account => "_tuwunel/oidc/account_callback",
			| Self::Device => "_tuwunel/oidc/device_callback",
		}
	}
}

impl From<ReturnPage> for LoginTokenPurpose {
	fn from(page: ReturnPage) -> Self {
		match page {
			| ReturnPage::Complete => Self::Complete,
			| ReturnPage::Account => Self::Account,
			| ReturnPage::Device => Self::Device,
		}
	}
}

/// MSC2967 device-scope prefixes, stable spelling first.
const DEVICE_SCOPE_PREFIXES: [&str; 2] =
	["urn:matrix:client:device:", "urn:matrix:org.matrix.msc2967.client:device:"];

/// MSC2967 scopes for the whole Client-Server API, stable spelling first.
const API_SCOPES: [&str; 2] =
	["urn:matrix:client:api:*", "urn:matrix:org.matrix.msc2967.client:api:*"];

/// Restricts a requested OAuth scope to supported tokens per RFC 6749 §3.3.
///
/// Recognized tokens retain their request order, with an MSC2967 device ID
/// returned separately when present. Unknown tokens are dropped unless `strict`
/// is set. Multiple device scopes, empty device IDs, and IDs outside the RFC
/// 6749 scope-token character set return an error. So does a request without the
/// API scope: every token issued here opens the whole Client-Server API, so none
/// is issued to a client that did not ask for that.
pub fn narrow_scope(requested: &str, strict: bool) -> Result<(String, Option<String>)> {
	let mut granted = String::new();
	let mut device_id: Option<&str> = None;

	for token in requested.split_whitespace() {
		let keep = if let Some(id) = DEVICE_SCOPE_PREFIXES
			.iter()
			.find_map(|prefix| token.strip_prefix(prefix))
		{
			if device_id.is_some() {
				return Err!(Request(InvalidParam("more than one device scope requested")));
			}
			if id.is_empty() || !id.bytes().all(is_scope_char) {
				return Err!(Request(InvalidParam("device id contains an invalid character")));
			}

			device_id = Some(id);
			true
		} else {
			token == "openid" || API_SCOPES.contains(&token)
		};

		if keep {
			if !granted.is_empty() {
				granted.push(' ');
			}

			granted.push_str(token);
		} else if strict {
			return Err!(Request(InvalidParam("unsupported scope requested")));
		}
	}

	if !requested
		.split_whitespace()
		.any(|token| API_SCOPES.contains(&token))
	{
		return Err!(Request(InvalidParam("the scope must include urn:matrix:client:api:*")));
	}

	Ok((granted, device_id.map(ToOwned::to_owned)))
}

/// RFC 6749 appendix A NQCHAR: printable ASCII except space, double quote
/// and backslash. MSC4108 clients use unpadded base64 device ids.
#[inline]
fn is_scope_char(b: u8) -> bool { b.is_ascii_graphic() && !matches!(b, b'"' | b'\\') }
