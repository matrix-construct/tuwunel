use axum::{Json, extract::State};
use serde_json::{Value, json};

use super::Shared;

pub(super) async fn discover(State(stand_in): Shared) -> Json<Value> {
	let issuer = &stand_in.issuer;

	Json(json!({
		"issuer": issuer,
		"authorization_endpoint": format!("{issuer}/authorize"),
		"token_endpoint": format!("{issuer}/token"),
		"userinfo_endpoint": format!("{issuer}/userinfo"),
	}))
}
