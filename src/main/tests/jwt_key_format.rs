#![cfg(test)]
#![cfg(feature = "jwt_login")]

use reqwest::StatusCode;
use serde_json::{Value, json};
use tuwunel_core::{
	Err, Result, err,
	jwt::{EncodingKey, Header, encode},
	ruma::UserId,
};
use tuwunel_service::Services;

use self::fixture::boot;

#[expect(
	dead_code,
	reason = "Only listener readiness is shared with the client API harness."
)]
mod client;
mod fixture;

/// A base64-encoded HMAC key. Whole four-character groups need no padding.
const JWT_KEY_BASE64: &str = "dHV3dW5lbC1qd3Qta2V5LWZvcm1hdC10ZXN0";

/// `B64HMAC` is the key format the configuration reference and
/// `docs/authentication/jwt.md` name for a base64 key. Both it and the
/// `HMACB64` spelling accepted before must verify a token signed with the
/// decoded key.
#[test]
fn jwt_base64_key_formats_are_accepted() -> Result {
	for format in ["B64HMAC", "HMACB64"] {
		exercise_server(format)?;
	}

	Ok(())
}

fn exercise_server(format: &str) -> Result {
	let key = format!("jwt.key=\"{JWT_KEY_BASE64}\"");
	let key_format = format!("jwt.format=\"{format}\"");

	let options = [
		"logging.global_default=false",
		"jwt.enable=true",
		key.as_str(),
		key_format.as_str(),
		"jwt.algorithm=\"HS256\"",
		"jwt.register_user=false",
	];

	boot(&format!("jwt-key-format-{format}"), options, async |services, base| {
		exercise(services, base, format).await
	})
}

async fn exercise(services: &Services, base: &str, format: &str) -> Result {
	let user_id = UserId::parse_with_server_name("keyformat", services.globals.server_name())?;
	services
		.users
		.create(&user_id, Some("test-password"), None)
		.await?;

	let key = EncodingKey::from_base64_secret(JWT_KEY_BASE64)
		.map_err(|error| err!("the test key is not valid base64: {error}"))?;
	let token = encode(&Header::default(), &json!({"sub": user_id.localpart()}), &key)
		.map_err(|error| err!("failed to mint a JWT login token: {error}"))?;

	let response = services
		.client
		.clients
		.default
		.post(format!("{base}/_matrix/client/v3/login"))
		.json(&json!({"type": "org.matrix.login.jwt", "token": token}))
		.send()
		.await?;

	let status = response.status();
	let body: Value = response.json().await?;

	if status != StatusCode::OK {
		return Err!("jwt.format = {format}: expected 200, got {status}: {body}");
	}

	Ok(())
}
