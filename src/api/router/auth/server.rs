use axum::RequestPartsExt;
use axum_extra::{TypedHeader, headers::Authorization, typed_header::TypedHeaderRejectionReason};
use http::{request::Parts, uri::PathAndQuery};
use ruma::{
	CanonicalJsonName, CanonicalJsonObject, CanonicalJsonValue, ServerName,
	api::federation::{authentication::XMatrix, discovery::VerifyKey},
	signatures::{VerificationError, verify_canonical_json_bytes, verify_json},
};
use serde::Serialize;
use serde_json::to_vec;
use tuwunel_core::{Err, Result, debug_error, debug_warn, err, warn};
use tuwunel_service::{
	Services,
	server_keys::{PubKeyMap, PubKeys},
};

use super::{Auth, Request, transaction::Transaction};
use crate::router::args::serialize_body;

type Member = (CanonicalJsonName, CanonicalJsonValue);
type Value = CanonicalJsonValue;

/// The object an X-Matrix signature covers, for a transaction read item by item.
///
/// It is signed as canonical JSON, whose keys are sorted, and fields serialize
/// in the order they are declared: keep that order alphabetical.
#[derive(Serialize)]
struct SignedRequest<'a> {
	content: &'a Transaction<'a>,
	destination: &'a ServerName,
	method: &'a str,
	origin: &'a ServerName,
	uri: &'a str,
}

/// Authenticates the server that signed a request.
///
/// A body that is present but was not parsed is a transaction holding an item
/// that cannot be. It is verified whole, then replaced by one without the item.
pub(super) async fn auth_server(
	services: &Services,
	request: &mut Request,
	body: Option<&CanonicalJsonValue>,
) -> Result<Auth> {
	let unparsed = body.is_none() && !request.body.is_empty();
	let transaction = unparsed
		.then(|| Transaction::parse(&request.body))
		.transpose()?;

	let x_matrix = parse_x_matrix(&mut request.parts).await?;

	auth_server_checks(services, &x_matrix)?;

	let destination = services.globals.server_name();
	let origin = &x_matrix.origin;
	let key = services
		.server_keys
		.get_request_key(origin, &x_matrix.key)
		.await
		.map_err(|e| {
			err!(Request(Forbidden(debug_warn!("Failed to fetch signing keys: {e}"))))
		})?;

	let verified = match transaction.as_ref() {
		| Some(content) => verify_transaction(request, destination, &x_matrix, &key, content),
		| None => verify_canonical(request, destination, &x_matrix, key, body),
	};

	if let Err(e) = verified {
		debug_error!("Failed to verify federation request from {origin}: {e}");
		if request.parts.uri.to_string().contains('@') {
			warn!(
				"Request uri contained '@' character. Make sure your reverse proxy gives \
				 tuwunel the raw uri (apache: use nocanon)"
			);
		}

		return Err!(Request(Forbidden("Failed to verify X-Matrix signatures.")));
	}

	if let Some(transaction) = transaction {
		debug_warn!(
			%origin,
			dropped = transaction.quoted(),
			"Transaction is not canonical JSON, so its items were parsed one by one"
		);

		request.body = serialize_body(&transaction.without_quoted());
	}

	Ok(Auth {
		origin: origin.to_owned().into(),
		..Auth::default()
	})
}

fn auth_server_checks(services: &Services, x_matrix: &XMatrix) -> Result {
	services.config.require_federation()?;

	let destination = services.globals.server_name();
	let claimed = x_matrix.destination.as_deref();

	if claimed.is_some_and(|claimed| claimed != destination) {
		return Err!(Request(Unauthorized("Invalid destination.")));
	}

	services
		.config
		.require_remote_permitted(&x_matrix.origin)
}

async fn parse_x_matrix(parts: &mut Parts) -> Result<XMatrix> {
	let TypedHeader(Authorization(x_matrix)) = parts
		.extract::<TypedHeader<Authorization<XMatrix>>>()
		.await
		.map_err(|e| {
			let msg = match e.reason() {
				| TypedHeaderRejectionReason::Missing => "Missing Authorization header.",
				| TypedHeaderRejectionReason::Error(_) => "Invalid X-Matrix signatures.",
				| _ => "Unknown header-related error",
			};

			err!(Request(Forbidden(debug_warn!("{msg}: {e}"))))
		})?;

	Ok(x_matrix)
}

/// Verifies the signature over a transaction with items that cannot be parsed.
///
/// Those items are covered in the text they came in, so none can be changed,
/// added or removed. The signature holds if the sender wrote them canonically.
fn verify_transaction(
	request: &Request,
	destination: &ServerName,
	x_matrix: &XMatrix,
	key: &VerifyKey,
	content: &Transaction<'_>,
) -> Result<(), VerificationError> {
	let signed = to_vec(&SignedRequest {
		content,
		destination,
		method: request.parts.method.as_str(),
		origin: &x_matrix.origin,
		uri: signature_uri(request),
	})?;

	verify_canonical_json_bytes(
		&x_matrix.key.algorithm(),
		key.key.as_bytes(),
		x_matrix.sig.as_bytes(),
		&signed,
	)
}

/// Verifies the signature over a request whose body, if any, is canonical.
///
/// A request with no body is signed without content, so the signed object must
/// not mention any.
fn verify_canonical(
	request: &Request,
	destination: &ServerName,
	x_matrix: &XMatrix,
	key: VerifyKey,
	body: Option<&CanonicalJsonValue>,
) -> Result<(), VerificationError> {
	let origin = x_matrix.origin.as_str();
	let key_id = x_matrix.key.as_str();
	let signature: [Member; 1] = [(key_id.into(), Value::String(x_matrix.sig.to_string()))];

	let signatures: [Member; 1] = [(origin.into(), Value::Object(signature.into()))];
	let content = body.cloned().map(|body| ("content".into(), body));

	let authorization: [Member; 5] = [
		("destination".into(), Value::String(destination.into())),
		("method".into(), Value::String(request.parts.method.as_str().into())),
		("origin".into(), Value::String(origin.into())),
		("signatures".into(), Value::Object(signatures.into())),
		("uri".into(), Value::String(signature_uri(request).into())),
	];

	let authorization: CanonicalJsonObject = authorization.into_iter().chain(content).collect();

	let keys: PubKeys = [(key_id.into(), key.key)].into();
	let keys: PubKeyMap = [(origin.into(), keys)].into();

	verify_json(&keys, &authorization)
}

fn signature_uri(request: &Request) -> &str {
	request
		.parts
		.uri
		.path_and_query()
		.map(PathAndQuery::as_str)
		.unwrap_or("/")
}
