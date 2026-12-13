use std::collections::HashMap;

use axum::{Form, Json, extract::State};
use serde_json::{Value, json};
use tuwunel_core::utils::time::now_secs;

use super::Shared;
use crate::jwt::sign;

type Fields = HashMap<String, String>;

pub(super) async fn token(State(stand_in): Shared, Form(form): Form<Fields>) -> Json<Value> {
	let (sub, nonce) = form["code"]
		.split_once('.')
		.expect("subject and nonce");

	let now = now_secs();
	let claims = json!({
		"iss": stand_in.issuer,
		"sub": sub,
		"aud": form["client_id"],
		"exp": now.saturating_add(300),
		"iat": now,
		"nonce": nonce,
	});

	Json(json!({
		"access_token": sub,
		"id_token": sign("stand-in", &claims).expect("signed ID token"),
		"token_type": "Bearer",
	}))
}
