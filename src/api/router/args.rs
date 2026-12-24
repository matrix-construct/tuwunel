use std::{any::TypeId, fmt::Debug, net::IpAddr, ops::Deref};

use axum::{body::Body, extract::FromRequest};
use axum_extra::extract::cookie::CookieJar;
use bytes::{BufMut, Bytes, BytesMut};
use http::{Method, Request as HttpRequest};
use ruma::{
	CanonicalJsonObject, CanonicalJsonValue, DeviceId, OwnedDeviceId, OwnedServerName,
	OwnedUserId, ServerName, UserId,
	api::{
		IncomingRequest, IncomingRequestExt,
		client::{
			appservice::fed_proxy::unstable::Request as FedProxyRequest,
			media::{
				create_content::v3::Request as UploadRequest,
				create_content_async::v3::Request as AsyncUploadRequest,
			},
			membership::is_joined::unstable::Request as IsJoinedRequest,
		},
		error::{DeserializationError, FromHttpRequestError},
		federation::transactions::send_transaction_message::v1::Request as TransactionRequest,
	},
};
use serde::Serialize;
use serde_json::{Value as JsonValue, from_slice};
use tuwunel_core::{
	Err, Error, Result, err, implement, smallvec::SmallVec, utils::string::EMPTY,
};
use tuwunel_matrix::Requester;
use tuwunel_service::{Services, appservice::RegistrationInfo};

use super::{
	auth::{Auth, AuthDispatch, Scheme, admin::require_admin, auth},
	client_ip::rate_limit_ip,
	request::{Request, from as request_from},
};
use crate::State;

type PathArgs<'a> = SmallVec<[&'a str; 8]>;

/// Extracts a typed Ruma request and its authentication context.
///
/// Administrator-only routes defer JSON errors until authorization succeeds, and
/// appservice-only routes until the token is accepted, so a refused credential
/// is reported ahead of a malformed body. Ordinary routes reject malformed JSON
/// before authentication. A route that is not `BOXED` keeps its request future
/// unboxed when debug assertions are disabled.
#[derive(Debug)]
pub struct Args<T, const ADMIN: bool = false, const BOXED: bool = true> {
	/// Request struct body
	pub body: T,

	/// Cookies received from the useragent.
	pub cookie: CookieJar,

	/// Authenticated X-Matrix origin, absent for non-federation requests.
	pub origin: Option<OwnedServerName>,

	/// Authenticated local user, absent when no local user is identified.
	pub sender_user: Option<OwnedUserId>,

	/// Authenticated local device, absent for device-less authentication.
	pub sender_device: Option<OwnedDeviceId>,

	/// Authenticated appservice registration, absent for other callers.
	pub appservice_info: Option<RegistrationInfo>,

	/// Parsed canonical JSON, absent for raw or noncanonical request bodies.
	pub json_body: Option<CanonicalJsonValue>,

	/// Client address for password throttling, resolved independently of legacy IP hints.
	pub rate_limit_ip: Result<IpAddr, &'static str>,
}

/// Requires administrator authorization before returning request body errors.
///
/// Routes opt in through this alias; the default extractor defers those errors
/// only on appservice-only routes.
pub type ArgsAdmin<T> = Args<T, true>;

/// Keeps a high-rate route's request future unboxed when debug assertions are off.
///
/// Every other route shares one routing stack behind a box, which costs an
/// allocation per request and saves compiling a stack per route.
pub type ArgsInline<T> = Args<T, false, false>;

/// Returns the authenticated user and device, for serving events to them.
///
/// A request without a device ID is accepted, with no device. Panics if the
/// endpoint's authentication scheme did not identify a user.
#[implement(
	Args,
	generics = "<T, const ADMIN: bool, const BOXED: bool>",
	params = "<T, ADMIN, BOXED>"
)]
#[inline]
pub fn requester(&self) -> Requester<'_> {
	Requester {
		user_id: self.sender_user(),
		device_id: self.sender_device.as_deref(),
	}
}

/// Returns the user authenticated for a route requiring a user identity.
///
/// Panics if the endpoint's authentication scheme did not identify a user.
#[implement(
	Args,
	generics = "<T, const ADMIN: bool, const BOXED: bool>",
	params = "<T, ADMIN, BOXED>"
)]
#[inline]
pub fn sender_user(&self) -> &UserId {
	self.sender_user
		.as_deref()
		.expect("user must be authenticated for this handler")
}

/// Returns the server authenticated for a federation route.
///
/// Panics if the endpoint's authentication scheme did not identify a server.
#[implement(
	Args,
	generics = "<T, const ADMIN: bool, const BOXED: bool>",
	params = "<T, ADMIN, BOXED>"
)]
#[inline]
pub fn origin(&self) -> &ServerName {
	self.origin
		.as_deref()
		.expect("server must be authenticated for this handler")
}

/// Returns the authenticated device or rejects a device-less request.
///
/// User authentication alone does not guarantee a device identity.
#[implement(
	Args,
	generics = "<T, const ADMIN: bool, const BOXED: bool>",
	params = "<T, ADMIN, BOXED>"
)]
#[inline]
pub fn sender_device(&self) -> Result<&DeviceId> {
	self.sender_device
		.as_deref()
		.ok_or(err!(Request(Forbidden("user must be authenticated and device identified"))))
}

impl<T, const ADMIN: bool, const BOXED: bool> Deref for Args<T, ADMIN, BOXED>
where
	T: Sync,
{
	type Target = T;

	fn deref(&self) -> &Self::Target { &self.body }
}

impl<T, const ADMIN: bool, const BOXED: bool> FromRequest<State, Body> for Args<T, ADMIN, BOXED>
where
	T: IncomingRequest + Debug + Send + Sync + 'static,
	T::Authentication: AuthDispatch,
{
	type Rejection = Error;

	#[tracing::instrument(name = "ar", level = "debug", skip_all, err(level = "debug"))]
	async fn from_request(
		request: HttpRequest<Body>,
		services: &State,
	) -> Result<Self, Self::Rejection> {
		let route = TypeId::of::<T>();
		let scheme = T::Authentication::SCHEME;
		let request = request_from(services, request).await?;
		let json_body = match ADMIN || scheme == Scheme::AppserviceToken {
			| true => parse_json(&request, route, scheme),
			| false => Ok(parse_json(&request, route, scheme)?),
		};

		let json = json_body.as_ref().ok().and_then(Option::as_ref);
		let (request, auth) = authenticate::<T>(request, services, json, route).await?;

		_ = request
			.parts
			.extensions
			.get::<tracing::Span>()
			.inspect(|span| record_auth_context(span, &auth));

		if ADMIN {
			let sender = auth.sender_user.as_deref().ok_or_else(|| {
				err!(Request(Forbidden("Only server administrators can use this endpoint")))
			})?;

			require_admin(services, sender).await?;
		}

		make_args(services, request, json_body?, auth, route)
	}
}

pub(super) fn record_auth_context(span: &tracing::Span, auth: &Auth) {
	_ = auth
		.sender_user
		.as_deref()
		.inspect(|sender_user| {
			span.record("user_id", sender_user.as_str());
		});

	_ = auth
		.sender_device
		.as_deref()
		.inspect(|sender_device| {
			span.record("device_id", sender_device.as_str());
		});

	_ = auth.origin.as_deref().inspect(|origin| {
		span.record("origin", origin.as_str());
	});
}

/// Parses canonical JSON while retaining ordinary JSON for typed deserialization.
///
/// A raw-body route's bytes are never parsed and pass through unchanged. Empty
/// POST and DELETE bodies on other routes become objects for UIA. An unsigned
/// PUT must carry a body: its request type would read an absent one as an empty
/// object, which can clear what is stored.
///
/// A server-signed body must be canonical JSON because its signature covers only
/// the canonical form; only a zero-byte body is authenticated without content.
/// A transaction that is not canonical comes back absent: authentication parses
/// each of its items alone and verifies the signature over the whole body.
pub(super) fn parse_json(
	request: &Request,
	route: TypeId,
	scheme: Scheme,
) -> Result<Option<CanonicalJsonValue>> {
	if takes_raw_body(route) {
		return Ok(None);
	}

	let json_body = from_slice(&request.body).ok();
	let signed = scheme == Scheme::ServerSignatures;
	let json_endpoint = signed
		|| matches!(
			request.parts.method,
			Method::POST | Method::PUT | Method::DELETE | Method::PATCH
		);

	if json_body.is_some() || !json_endpoint {
		return Ok(json_body);
	}

	let may_omit = matches!(request.parts.method, Method::POST | Method::DELETE);
	let empty = match signed {
		| true => request.body.is_empty(),
		| false => may_omit && request.body.iter().all(u8::is_ascii_whitespace),
	};

	if signed && !empty && is_transaction(route) {
		return Ok(None);
	}

	if !empty {
		require_json(&request.body)?;

		if signed {
			return Err!(Request(BadJson("Request body is not canonical JSON.")));
		}
	}

	let synthesize = empty && may_omit;
	let empty_object = synthesize.then(|| CanonicalJsonValue::Object(CanonicalJsonObject::new()));

	Ok(empty_object)
}

/// Refuses a body that is not JSON, whether or not it is canonical.
pub(super) fn require_json(body: &[u8]) -> Result {
	from_slice(body)
		.map(|_: JsonValue| ())
		.map_err(|_| err!(Request(NotJson("Request body is not valid JSON."))))
}

/// Identifies the routes whose request body is an uploaded file, not JSON.
///
/// These are the media uploads the specification exempts from JSON request
/// bodies and the only ruma requests declaring a raw body; a new one belongs
/// here too, so its bytes are stored and served exactly as sent.
fn takes_raw_body(route: TypeId) -> bool {
	route == TypeId::of::<UploadRequest>() || route == TypeId::of::<AsyncUploadRequest>()
}

fn is_transaction(route: TypeId) -> bool { route == TypeId::of::<TransactionRequest>() }

/// Authenticates a request while retaining the headers consumed by extraction.
///
/// The parsed canonical body remains available to federation authentication.
async fn authenticate<T>(
	mut request: Request,
	services: &State,
	json_body: Option<&CanonicalJsonValue>,
	route: TypeId,
) -> Result<(Request, Auth)>
where
	T: IncomingRequest + Debug + Send + Sync + 'static,
	T::Authentication: AuthDispatch,
{
	let auth = auth::<T::Authentication>(services, &mut request, json_body, route).await?;

	Ok((request, auth))
}

/// Builds typed arguments after authentication and any UIA body merge.
///
/// Re-serializing an object body canonically, merged or not, is deliberate: a
/// duplicate key keeps its last value, as in Synapse, and a federation request
/// parses from the content its X-Matrix signature was checked against.
///
/// Transfers the original HTTP parts without cloning headers or the URI.
fn make_args<T, const ADMIN: bool, const BOXED: bool>(
	services: &Services,
	request: Request,
	json_body: Option<CanonicalJsonValue>,
	auth: Auth,
	route: TypeId,
) -> Result<Args<T, ADMIN, BOXED>>
where
	T: IncomingRequest,
{
	let json_body = json_body.map(|json| match json {
		| CanonicalJsonValue::Object(json) => restore_body(services, json, &auth, route).into(),
		| json => json,
	});

	let body = json_body
		.as_ref()
		.filter(|json| json.is_object())
		.map_or(request.body, serialize_body);

	let rate_limit_ip = rate_limit_ip(&request.parts).map_err(|(_, message)| message);
	let path: PathArgs<'_> = request.path.iter().map(AsRef::as_ref).collect();
	let http_request = HttpRequest::from_parts(request.parts, body.as_ref());
	let body =
		T::try_from_http_request(http_request, &path).map_err(|e| parse_error(route, &e))?;

	Ok(Args {
		body,
		cookie: request.cookie,
		origin: auth.origin,
		sender_user: auth.sender_user,
		sender_device: auth.sender_device,
		appservice_info: auth.appservice_info,
		json_body,
		rate_limit_ip,
	})
}

/// Restores omitted fields from a UIA session for the same request type.
///
/// Current request fields take precedence over the saved initial request.
fn restore_body(
	services: &Services,
	json_body: CanonicalJsonObject,
	auth: &Auth,
	route: TypeId,
) -> CanonicalJsonObject {
	let uiaa_request = json_body
		.get("auth")
		.and_then(CanonicalJsonValue::as_object)
		.and_then(|auth| auth.get("session"))
		.and_then(CanonicalJsonValue::as_str)
		.and_then(|session| {
			let user_id = auth.sender_user.clone().unwrap_or_else(|| {
				UserId::parse_with_server_name(EMPTY, services.globals.server_name())
					.expect("valid user_id")
			});

			services.uiaa.get_uiaa_request(
				&user_id,
				auth.sender_device.as_deref(),
				session,
				route,
			)
		});

	uiaa_request
		.and_then(|json| match json {
			| CanonicalJsonValue::Object(json) => Some(json),
			| _ => None,
		})
		.into_iter()
		.flatten()
		.fold(json_body, |mut json, (key, value)| {
			json.entry(key).or_insert(value);

			json
		})
}

/// Serializes a canonical body directly into the HTTP byte buffer.
///
/// Canonical JSON values are always serializable, including restored UIA bodies
/// and a transaction whose bad items were dropped. The caller passes nothing
/// else: a value that cannot be serialized panics.
pub(super) fn serialize_body<T: Serialize>(json_body: &T) -> Bytes {
	let mut buf = BytesMut::new().writer();

	serde_json::to_writer(&mut buf, json_body).expect("value serialization can't fail");

	buf.into_inner().freeze()
}

/// Maps a request that failed to parse to its error.
///
/// Malformed input answers `M_BAD_JSON`. On the routes whose MSC names
/// parameter errors, an absent required field answers `M_MISSING_PARAM`
/// instead, and any other unparsable value, path and query parameters
/// included, answers `M_INVALID_PARAM`.
fn parse_error(route: TypeId, error: &FromHttpRequestError) -> Error {
	match error {
		| _ if !names_param_errors(route) => err!(Request(BadJson(debug_warn!("{error}")))),
		| error if is_missing_field(error) => err!(Request(MissingParam(debug_warn!("{error}")))),
		| _ => err!(Request(InvalidParam(debug_warn!("{error}")))),
	}
}

/// Identifies the routes whose MSC names the errcodes for unparsable input.
///
/// These are MSC4502's `is_joined` and MSC4512's `fed_proxy`.
fn names_param_errors(route: TypeId) -> bool {
	route == TypeId::of::<IsJoinedRequest>() || route == TypeId::of::<FedProxyRequest>()
}

/// Reports whether a body failed to parse on an absent required field.
///
/// serde_json does not expose the case structurally, so this reads the message
/// serde's `de::Error::missing_field` writes. Only bodies are checked: neither
/// route has a required query parameter, and a matched route has its path.
fn is_missing_field(error: &FromHttpRequestError) -> bool {
	matches!(
		error,
		FromHttpRequestError::Deserialization(DeserializationError::Json(error))
			if error.is_data() && error.to_string().starts_with("missing field")
	)
}

#[cfg(test)]
mod tests {
	use std::any::TypeId;

	use axum::extract::Path;
	use axum_extra::extract::cookie::CookieJar;
	use bytes::Bytes;
	use http::{Method, Request as HttpRequest, StatusCode};
	use ruma::{CanonicalJsonValue, api::error::ErrorKind};

	use super::{Request, Scheme, TransactionRequest, parse_json};
	use crate::router::request::{PathParams, QueryParams};

	#[test]
	fn signed_body_must_be_canonical() {
		for method in [Method::GET, Method::PUT, Method::POST] {
			for body in [r#"{"x":0.5}"#, r#"{"x":9007199254740992}"#] {
				let request = request(method.clone(), body);
				let error = parse_json(&request, TypeId::of::<()>(), Scheme::ServerSignatures)
					.unwrap_err();

				assert_eq!(error.status_code(), StatusCode::BAD_REQUEST);
				assert_eq!(error.kind(), ErrorKind::BadJson);
			}
		}
	}

	#[test]
	fn only_a_transaction_is_left_unparsed() {
		let transaction = TypeId::of::<TransactionRequest>();
		let scheme = Scheme::ServerSignatures;
		let fraction = request(Method::PUT, r#"{"pdus":[0.5]}"#);
		let canonical = request(Method::PUT, r#"{"pdus":[]}"#);

		assert_eq!(parse_json(&fraction, transaction, scheme).unwrap(), None);
		assert!(
			parse_json(&canonical, transaction, scheme)
				.unwrap()
				.is_some()
		);

		let error = parse_json(&fraction, TypeId::of::<()>(), scheme).unwrap_err();

		assert_eq!(error.kind(), ErrorKind::BadJson);
	}

	#[test]
	fn client_body_stays_lenient() {
		for method in [Method::PUT, Method::POST] {
			for scheme in [Scheme::AccessToken, Scheme::None] {
				let request = request(method.clone(), r#"{"x":0.5}"#);

				assert_eq!(parse_json(&request, TypeId::of::<()>(), scheme).unwrap(), None);
			}
		}

		for scheme in [Scheme::AccessToken, Scheme::None] {
			let request = request(Method::POST, " \t\r\n");

			assert_eq!(
				parse_json(&request, TypeId::of::<()>(), scheme).unwrap(),
				Some(CanonicalJsonValue::Object(Default::default()))
			);
		}
	}

	#[test]
	fn only_a_put_needs_a_body() {
		for scheme in [Scheme::AccessToken, Scheme::None] {
			for body in ["", " \t\r\n"] {
				let put = request(Method::PUT, body);
				let error = parse_json(&put, TypeId::of::<()>(), scheme).unwrap_err();

				assert_eq!(error.status_code(), StatusCode::BAD_REQUEST);
				assert_eq!(error.kind(), ErrorKind::NotJson);
			}

			for method in [Method::POST, Method::DELETE] {
				let request = request(method, "");

				assert_eq!(
					parse_json(&request, TypeId::of::<()>(), scheme).unwrap(),
					Some(CanonicalJsonValue::Object(Default::default()))
				);
			}
		}
	}

	#[test]
	fn signed_empty_body_unchanged() {
		let put = request(Method::PUT, "");
		let post = request(Method::POST, "");
		let scheme = Scheme::ServerSignatures;

		assert_eq!(parse_json(&put, TypeId::of::<()>(), scheme).unwrap(), None);
		assert_eq!(
			parse_json(&post, TypeId::of::<()>(), scheme).unwrap(),
			Some(CanonicalJsonValue::Object(Default::default()))
		);
	}

	#[test]
	fn signed_garbage_body_is_not_json() {
		for method in [Method::GET, Method::PUT, Method::POST] {
			for body in ["{", " \t\r\n"] {
				let request = request(method.clone(), body);
				let error = parse_json(&request, TypeId::of::<()>(), Scheme::ServerSignatures)
					.unwrap_err();

				assert_eq!(error.status_code(), StatusCode::BAD_REQUEST);
				assert_eq!(error.kind(), ErrorKind::NotJson);
			}
		}
	}

	fn request(method: Method, body: &'static str) -> Request {
		let (parts, ()) = HttpRequest::builder()
			.method(method)
			.uri("/")
			.body(())
			.unwrap()
			.into_parts();

		let query = QueryParams {
			user_id: None,
			device_id: None,
			msc3202_device_id: None,
		};

		Request {
			cookie: CookieJar::default(),
			path: Path(PathParams::new()),
			query,
			body: Bytes::from_static(body.as_bytes()),
			parts,
		}
	}
}
