use std::{
	any::TypeId,
	fmt::{Debug, Display},
	net::IpAddr,
	ops::Deref,
};

use axum::{body::Body, extract::FromRequest};
use axum_extra::extract::cookie::CookieJar;
use bytes::{BufMut, Bytes, BytesMut};
use http::{Method, Request as HttpRequest};
use ruma::{
	CanonicalJsonObject, CanonicalJsonValue, DeviceId, ID_MAX_BYTES, OwnedDeviceId,
	OwnedServerName, OwnedUserId, ServerName, UserId,
	api::{
		IncomingRequest, IncomingRequestExt,
		client::{
			appservice::fed_proxy::unstable::Request as FedProxyRequest,
			delayed_events::send_delayed_event::v3::Request as SendDelayedEventRequest,
			media::{
				create_content::v3::Request as UploadRequest,
				create_content_async::v3::Request as AsyncUploadRequest,
			},
			membership::{
				get_mutual_rooms::{
					msc2666::Request as UnstableMutualRoomsRequest,
					v1::Request as MutualRoomsRequest,
				},
				is_joined::unstable::Request as IsJoinedRequest,
			},
			profile::set_profile_field::v3::Request as SetProfileFieldRequest,
			push::set_pusher::v3::Request as SetPusherRequest,
			receipt::create_receipt::v3::Request as CreateReceiptRequest,
		},
		error::{DeserializationError, FromHttpRequestError},
		federation::transactions::send_transaction_message::v1::Request as TransactionRequest,
		path_builder::PathBuilder,
	},
};
use serde::Serialize;
use serde_json::{Value as JsonValue, from_slice, value::RawValue as RawJsonValue};
use tuwunel_core::{
	Err, Error, Result, debug_warn, err, implement, smallvec::SmallVec, utils::string::EMPTY,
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
		if signed {
			require_json(&request.body)?;

			return Err!(Request(BadJson("Request body is not canonical JSON.")));
		}

		require_client_json(&request.body)?;
	}

	let synthesize = empty && may_omit;
	let empty_object = synthesize.then(|| CanonicalJsonValue::Object(CanonicalJsonObject::new()));

	Ok(empty_object)
}

/// Refuses a client's body that is not JSON, or that is and cannot be read.
///
/// Valid JSON may hold a number out of range or nest too deeply, which is a bad
/// body rather than none.
fn require_client_json(body: &[u8]) -> Result {
	require_json(body).or_else(|error| match from_slice::<&RawJsonValue>(body) {
		| Ok(_) => Err!(Request(BadJson("Request body holds a value that cannot be read."))),
		| Err(_) => Err(error),
	})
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

	if T::PATH_BUILDER
		.all_paths()
		.next()
		.is_some_and(|template| has_over_long_room(template, &path))
	{
		return Err!(Request(InvalidParam(
			"A room ID or alias is longer than {ID_MAX_BYTES} bytes."
		)));
	}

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

/// Whether a path holds a room ID or an alias over the length limit.
///
/// Ruma is built to take identifiers of any length. The parameter's name in
/// the endpoint's path decides, since a file name or a tag may begin as a room
/// ID does. User IDs are left out, since an older version may have made
/// accounts with longer ones.
fn has_over_long_room(template: &str, values: &[&str]) -> bool {
	template
		.split('/')
		.filter(|segment| segment.starts_with('{'))
		.zip(values)
		.filter(|(name, _)| matches!(*name, "{room_id}" | "{room_alias}" | "{room_id_or_alias}"))
		.any(|(_, value)| value.len() > ID_MAX_BYTES)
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
/// A malformed path or query value answers `M_INVALID_PARAM`, and a missing
/// query value `M_MISSING_PARAM`. A body answers `M_BAD_JSON`, except on the
/// routes whose text names the two parameter codes for it.
fn parse_error(route: TypeId, error: &FromHttpRequestError) -> Error {
	let param = is_param_error(error);
	let names_missing = if param {
		!names_missing_invalid(route)
	} else {
		names_missing_param(route)
	};

	debug_warn!(%error, "A request did not parse");

	match error {
		| _ if names_missing && is_missing_field(error) => err!(Request(MissingParam("{error}"))),
		| _ if param || names_param_errors(route) => err!(Request(InvalidParam("{error}"))),
		| _ => err!(Request(BadJson("{error}"))),
	}
}

/// Reports whether a path or query value failed to parse.
///
/// Ruma reads both through the query's deserializer, but for the ID of a push
/// rule named by a room or user, which it parses afterwards.
fn is_param_error(error: &FromHttpRequestError) -> bool {
	matches!(
		error,
		FromHttpRequestError::Deserialization(
			DeserializationError::Query(_) | DeserializationError::Ident(_)
		)
	)
}

/// Identifies the routes that use one error code for missing and malformed
/// query values.
///
/// The text of `mutual_rooms` lists both among the causes of its one 400, which
/// it shows with `M_INVALID_PARAM`.
fn names_missing_invalid(route: TypeId) -> bool {
	route == TypeId::of::<MutualRoomsRequest>()
		|| route == TypeId::of::<UnstableMutualRoomsRequest>()
}

/// Identifies the routes that name `M_MISSING_PARAM` for a key missing from the
/// body.
///
/// A profile field stands apart from the rest, since the text keeps
/// `M_BAD_JSON` for a value of the wrong type.
fn names_missing_param(route: TypeId) -> bool {
	names_param_errors(route) || route == TypeId::of::<SetProfileFieldRequest>()
}

/// Reports whether parsing failed on an absent required field.
///
/// Neither deserializer exposes the case structurally, so this reads the
/// message serde's `de::Error::missing_field` writes. A matched route has its
/// path, so the field is the body's or the query's.
fn is_missing_field(error: &FromHttpRequestError) -> bool {
	let FromHttpRequestError::Deserialization(error) = error else {
		return false;
	};

	match error {
		| DeserializationError::Json(error) if error.is_data() => reads_missing(error),
		| DeserializationError::Query(error) => reads_missing(error),
		| _ => false,
	}
}

fn reads_missing<E: Display>(error: &E) -> bool { error.to_string().starts_with("missing field") }

/// Identifies the routes that specify parameter error codes for malformed
/// input, the request body included.
///
/// MSC4195's token routes stay out: Synapse reads their `M_INVALID_PARAM` as a
/// refusal of the `url`.
fn names_param_errors(route: TypeId) -> bool {
	route == TypeId::of::<IsJoinedRequest>()
		|| route == TypeId::of::<FedProxyRequest>()
		|| route == TypeId::of::<SetPusherRequest>()
		|| route == TypeId::of::<CreateReceiptRequest>()
		|| route == TypeId::of::<SendDelayedEventRequest>()
}

#[cfg(test)]
mod tests {
	use std::any::TypeId;

	use axum::extract::Path;
	use axum_extra::extract::cookie::CookieJar;
	use bytes::Bytes;
	use http::{Method, Request as HttpRequest, StatusCode};
	use ruma::{
		CanonicalJsonValue,
		api::{
			IncomingRequestExt,
			client::{
				alias::{
					create_alias::v3::Request as CreateAlias, get_alias::v3::Request as GetAlias,
				},
				config::get_room_account_data::v3::Request as GetRoomAccountData,
				delayed_events::send_delayed_event::v3::Request as SendDelayedEvent,
				directory::set_room_visibility::v3::Request as SetVisibility,
				membership::{
					get_mutual_rooms::{
						msc2666::Request as UnstableMutualRooms, v1::Request as MutualRooms,
					},
					joined_members::v3::Request as JoinedMembers,
				},
				message::get_message_events::v3::Request as GetMessageEvents,
				profile::set_profile_field::v3::Request as SetProfileField,
				push::{
					set_pusher::v3::Request as SetPusher,
					set_pushrule::v3::Request as SetPushRule,
				},
				receipt::create_receipt::v3::Request as CreateReceipt,
				room::{
					Visibility, aliases::v3::Request as Aliases,
					create_room::v3::Request as CreateRoom,
					get_event_by_timestamp::v1::Request as GetEventByTimestamp,
				},
				session::login::v3::Request as Login,
			},
			error::ErrorKind::{self, InvalidParam, MissingParam},
			federation::event::get_room_state::v1::Request as GetRoomState,
		},
		profile::ProfileFieldValue,
	};

	use super::{
		Request, Scheme, TransactionRequest, has_over_long_room, parse_error, parse_json,
	};
	use crate::router::request::{PathParams, QueryParams};

	const ROOM: &str = "!room:example.org";
	const USER: &str = "@user:example.org";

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
	fn unreadable_client_json_is_bad_json() {
		let nested = ["[".repeat(200), "]".repeat(200)].concat().leak();
		let bodies = [
			(r#"{"x":1e999}"#, ErrorKind::BadJson),
			(&*nested, ErrorKind::BadJson),
			(r#"{"x":1e999"#, ErrorKind::NotJson),
			("{\"x\":01}", ErrorKind::NotJson),
		];

		for (body, kind) in bodies {
			let request = request(Method::PUT, body);
			let error =
				parse_json(&request, TypeId::of::<()>(), Scheme::AccessToken).unwrap_err();

			assert_eq!(error.kind(), kind, "{body}");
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

	#[test]
	fn a_malformed_path_or_query_value_is_an_invalid_param() {
		let alias = r#"{"room_id":"!room:example.org"}"#;
		let rule = r#"{"actions":[]}"#;
		let data = [USER, "nope", "m.tag"];

		assert_eq!(refusal::<CreateAlias>(&["nope"], "/", alias), InvalidParam);
		assert_eq!(refusal::<GetAlias>(&["nope"], "/", ""), InvalidParam);
		assert_eq!(refusal::<Aliases>(&["nope"], "/", ""), InvalidParam);
		assert_eq!(refusal::<JoinedMembers>(&["nope"], "/", ""), InvalidParam);
		assert_eq!(refusal::<GetRoomAccountData>(&data, "/", ""), InvalidParam);
		assert_eq!(refusal::<GetMessageEvents>(&[ROOM], "/?dir=b&limit=x", ""), InvalidParam);
		assert_eq!(refusal::<SetPushRule>(&["room", "nope"], "/", rule), InvalidParam);
	}

	fn refusal<T>(path: &[&str], uri: &'static str, body: &str) -> ErrorKind
	where
		T: IncomingRequestExt + 'static,
	{
		let request = HttpRequest::builder()
			.method(T::METHOD)
			.uri(uri)
			.body(body.as_bytes())
			.expect("the request is well formed");

		let error = T::try_from_http_request(request, path)
			.err()
			.expect("the request must not parse");

		parse_error(TypeId::of::<T>(), &error).kind()
	}

	#[test]
	fn a_room_id_or_alias_has_at_most_255_bytes() {
		let of_length = |sigil: &str, length: usize| {
			let padding = "\u{e9}".repeat(length / 2);

			format!("{sigil}{}{padding}", "x".repeat(length % 2))
		};

		let refused = |template: &str, sigil: &str, length: usize| {
			let value = of_length(sigil, length);

			has_over_long_room(template, &["first", &value])
		};

		for name in ["room_id", "room_alias", "room_id_or_alias"] {
			let template = format!("/_matrix/{{first}}/{name}/{{{name}}}");

			assert!(!refused(&template, "!", 254), "{name}");
			assert!(refused(&template, "!", 255), "{name}");
		}

		for name in ["user_id", "tag", "filename", "rule_id"] {
			let template = format!("/_matrix/{{first}}/{{{name}}}");

			assert!(!refused(&template, "#", 255), "{name}");
		}
	}

	#[test]
	fn a_missing_query_value_is_a_missing_param() {
		assert_eq!(refusal::<GetEventByTimestamp>(&[ROOM], "/?dir=f", ""), MissingParam);
		assert_eq!(refusal::<GetRoomState>(&[ROOM], "/", ""), MissingParam);
	}

	#[test]
	fn mutual_rooms_names_one_code() {
		for uri in ["/", "/?user_id=nope"] {
			assert_eq!(refusal::<MutualRooms>(&[], uri, ""), InvalidParam);
			assert_eq!(refusal::<UnstableMutualRooms>(&[], uri, ""), InvalidParam);
		}
	}

	#[test]
	fn some_bodies_name_their_parameters() {
		let pusher = |body| refusal::<SetPusher>(&[], "/", body);
		let receipt = |body| refusal::<CreateReceipt>(&[ROOM, "m.read", "$event"], "/", body);
		let delayed =
			|body| refusal::<SendDelayedEvent>(&[ROOM, "m.room.message", "txn"], "/", body);

		let no_app_id = r#"{
			"kind": "http", "pushkey": "key", "app_display_name": "a",
			"device_display_name": "d", "lang": "en", "data": {"url": "https://push.example"}
		}"#;

		let numeric_app_id = r#"{
			"app_id": 5,
			"kind": "http", "pushkey": "key", "app_display_name": "a",
			"device_display_name": "d", "lang": "en", "data": {"url": "https://push.example"}
		}"#;

		assert_eq!(pusher(no_app_id), MissingParam);
		assert_eq!(pusher(r#"{"app_id":"a","pushkey":"key"}"#), MissingParam);
		assert_eq!(pusher(numeric_app_id), InvalidParam);
		assert_eq!(receipt(r#"{"thread_id":5}"#), InvalidParam);

		for body in [
			r#"{"delay_ms":0,"content":{}}"#,
			r#"{"delay_ms":-1,"content":{}}"#,
			r#"{"delay_ms":"x","content":{}}"#,
		] {
			assert_eq!(delayed(body), InvalidParam, "{body}");
		}

		assert_eq!(delayed(r#"{"content":{}}"#), MissingParam);
	}

	#[test]
	fn a_profile_field_missing_from_its_body_is_a_missing_param() {
		let set = |body| refusal::<SetProfileField>(&[USER, "displayname"], "/", body);

		assert_eq!(set("{}"), MissingParam);
		assert_eq!(set(r#"{"avatar_url":"mxc://a/b"}"#), MissingParam);
		assert_eq!(set(r#"{"displayname":5}"#), ErrorKind::BadJson);
	}

	#[test]
	fn bodies_may_leave_optional_keys_out() {
		let listed: SetVisibility = parsed(&[ROOM], "{}");
		let field: SetProfileField =
			parsed(&[USER, "displayname"], r#"{"avatar_url":{"a":1},"displayname":"Alice"}"#);

		assert_eq!(listed.visibility, Visibility::Public);
		assert_eq!(field.value, ProfileFieldValue::DisplayName("Alice".into()));

		for kind in ["override", "underride"] {
			let request: SetPushRule = parsed(&[kind, "custom"], r#"{"actions":["notify"]}"#);

			assert_eq!(request.rule.rule_id(), "custom");
		}
	}

	fn parsed<T>(path: &[&str], body: &str) -> T
	where
		T: IncomingRequestExt,
	{
		let request = HttpRequest::builder()
			.method(T::METHOD)
			.uri("/")
			.body(body.as_bytes())
			.expect("the request is well formed");

		T::try_from_http_request(request, path).expect("the request parses")
	}

	#[test]
	fn any_other_body_is_bad_json() {
		let version = r#"{"room_version":1}"#;

		assert_eq!(refusal::<CreateRoom>(&[], "/", version), ErrorKind::BadJson);
		assert_eq!(refusal::<CreateAlias>(&["#a:example.org"], "/", "{}"), ErrorKind::BadJson);
		assert_eq!(refusal::<Login>(&[], "/", "{}"), ErrorKind::BadJson);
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
