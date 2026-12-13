//! Posts one callback to one receiver and reads its answer.
//!
//! The request carries the receiver's secret as a bearer token, read for each
//! call, and waits at most the receiver's `timeout`. Its answer is read up to
//! a fixed bound and classified; a failure anywhere is a fault, never an
//! error for the caller.

use std::{str::from_utf8, time::Duration};

use http::StatusCode;
use reqwest::{Client, Error as HttpError, header::ACCEPT};
use serde::de::IgnoredAny;
use serde_json::{Map, Value as JsonValue, from_slice, from_str};
use tuwunel_core::{
	Error, Result,
	config::antispam::{Callback, Receiver},
	err,
	utils::secret::resolve as resolve_secret,
};

use super::Body;
use crate::client::read_response_capped;

/// Bound on a receiver's answer; real answers are a few dozen bytes.
const MAX_ANSWER: usize = 64 * 1024;

type JsonObject = Map<String, JsonValue>;

/// A receiver's answer to one callback.
///
/// Only a deny is a refusal in itself; whether a fault refuses depends on the
/// receiver's `fail_open` for the callback.
#[derive(Debug)]
pub(super) enum Verdict {
	/// The receiver allows the action.
	Allow,

	/// The receiver refuses it, with its own text when it gave one.
	Deny(Option<String>),

	/// The receiver could not be asked or gave no usable answer.
	Fault(Error),

	/// The receiver was not asked, backing off after faults; it settles as a
	/// fault.
	Skipped,
}

/// Asks one receiver one callback; every failure is a fault.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn post(
	client: &Client,
	receiver: &Receiver,
	callback: Callback,
	body: &Body<'_>,
) -> Verdict {
	exchange(client, receiver, callback, body)
		.await
		.unwrap_or_else(Verdict::Fault)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn exchange(
	client: &Client,
	receiver: &Receiver,
	callback: Callback,
	body: &Body<'_>,
) -> Result<Verdict> {
	let secret = resolve_secret(
		receiver.authorization_file.as_deref(),
		receiver.authorization.as_deref(),
		"antispam authorization",
	)
	.ok_or_else(|| err!("No antispam authorization secret is set"))?;

	let response = client
		.post(receiver.url(callback).as_str())
		.bearer_auth(secret)
		.header(ACCEPT, "application/json")
		.json(body)
		.timeout(Duration::from_secs(receiver.timeout))
		.send()
		.await
		.map_err(HttpError::without_url)?;

	let status = response.status();
	let answer = read_response_capped(response, MAX_ANSWER).await?;

	Ok(classify(status, &answer))
}

/// Reads a receiver's answer.
///
/// A 2xx whose body is JSON allows. A 403 whose body is a JSON object denies,
/// as does a 400 whose object's `errcode` is `M_FORBIDDEN`, with the object's
/// `error` text. Every other answer is a fault, so a receiver's own failure
/// is never mistaken for a refusal.
pub(super) fn classify(status: StatusCode, body: &[u8]) -> Verdict {
	let verdict = match status {
		| _ if status.is_success() => from_utf8(body)
			.ok()
			.and_then(|text| from_str(text).ok())
			.map(|IgnoredAny| Verdict::Allow),
		| StatusCode::FORBIDDEN => from_slice(body).ok().map(deny),
		| StatusCode::BAD_REQUEST => from_slice(body).ok().filter(forbidden).map(deny),
		| _ => None,
	};

	verdict.unwrap_or_else(|| {
		Verdict::Fault(err!(BadServerResponse("Unusable antispam answer: {status}")))
	})
}

fn deny(mut answer: JsonObject) -> Verdict {
	let text = answer.remove("error").and_then(into_string);

	Verdict::Deny(text)
}

fn into_string(value: JsonValue) -> Option<String> {
	match value {
		| JsonValue::String(text) => Some(text),
		| _ => None,
	}
}

fn forbidden(answer: &JsonObject) -> bool {
	answer
		.get("errcode")
		.and_then(JsonValue::as_str)
		.eq(&Some("M_FORBIDDEN"))
}
