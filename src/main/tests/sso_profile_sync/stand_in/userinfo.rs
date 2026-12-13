use axum::{Json, extract::State, http::HeaderMap};
use reqwest::header::AUTHORIZATION;
use serde_json::{Value, json};

use super::{Claims, Shared};

pub(super) async fn userinfo(State(stand_in): Shared, headers: HeaderMap) -> Json<Value> {
	let sub = headers[AUTHORIZATION]
		.to_str()
		.expect("bearer token")
		.trim_start_matches("Bearer ");

	let Claims { username, name, picture } = stand_in
		.claims
		.lock()
		.expect("claims")
		.get(sub)
		.cloned()
		.unwrap_or_default();

	let username = username.unwrap_or_else(|| sub.to_owned());
	let claims = [("sub", json!(sub)), ("preferred_username", json!(username))]
		.into_iter()
		.chain(name.map(|name| ("name", json!(name))))
		.chain(picture.map(|picture| ("picture", json!(picture))))
		.map(|(claim, value)| (claim.to_owned(), value))
		.collect();

	Json(Value::Object(claims))
}
