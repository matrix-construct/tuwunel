#![cfg(test)]

mod client;

mod fixture;

use reqwest::StatusCode;
use serde_json::{Value, json};
use tuwunel_core::{Result, ruma::events::StateEventType};
use tuwunel_service::Services;

use self::{
	client::{Client, register},
	fixture::boot,
};

const OIDC_FEATURES: [&str; 6] = [
	"org.matrix.msc3861",
	"org.matrix.msc2964",
	"org.matrix.msc2965",
	"org.matrix.msc2966",
	"org.matrix.msc2967",
	"org.matrix.msc3824",
];

const TOKEN: &str = "versions-runtime-gates-test-access-token";

const FORCED_ENCRYPTION_FEATURES: [&str; 3] = [
	"io.element.e2ee_forced.private",
	"io.element.e2ee_forced.trusted_private",
	"io.element.e2ee_forced.public",
];

const UNSERVED_FEATURES: [&str; 2] = ["org.matrix.msc2836", "org.matrix.msc3575"];

#[test]
fn unstable_features_follow_runtime_state() -> Result {
	// One OIDC input alone leaves the server unbuilt, so the flags stay absent.
	let enabled = false;
	let unbuilt = [
		("versions-gates-off", None),
		("versions-gates-native", Some("authentication.oidc.native_auth=true")),
		("versions-gates-client", Some("well_known.client=\"https://localhost\"")),
	];

	for (name, input) in unbuilt {
		let options = ["logging.enable=false", "rooms.policy_server.enable=false"]
			.into_iter()
			.chain(input);

		boot(name, options, async |services, base| {
			check_features(services, base, enabled).await
		})?;
	}

	let enabled = true;
	let options = [
		"logging.enable=false",
		"well_known.client=\"https://localhost\"",
		"authentication.oidc.native_auth=true",
		"rooms.policy_server.enable=true",
	];

	boot("versions-gates-on", options, async |services, base| {
		check_features(services, base, enabled).await
	})
}

/// A server told to encrypt private rooms announces those presets alone, and
/// encrypts what it announces.
///
/// The client first sends no encryption event for any preset, then one of its
/// own, which the server leaves as it is.
#[test]
fn forced_encryption_is_announced_and_applied() -> Result {
	let options =
		["logging.enable=false", "encryption.enabled_by_default_for_room_type=\"invite\""];

	boot("versions-gates-encryption", options, check_forced_encryption)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn check_forced_encryption(services: &Services, base: &str) -> Result {
	let versions = versions(services, base).await?;
	let announced = FORCED_ENCRYPTION_FEATURES.map(|feature| {
		versions["unstable_features"]
			.get(feature)
			.and_then(Value::as_bool)
	});

	assert_eq!(announced, [Some(true), Some(true), None], "{versions}");

	register(services, "forced", TOKEN).await?;

	let client = Client { services, base, token: TOKEN };

	for (preset, forced) in
		[("private_chat", true), ("trusted_private_chat", true), ("public_chat", false)]
	{
		let room = client
			.create_room(&json!({ "preset": preset }))
			.await?;

		let encrypted = services
			.state_accessor
			.is_encrypted_room(&room)
			.await;

		assert_eq!(encrypted, forced, "{preset}");
	}

	let own = json!({ "algorithm": "m.megolm.v1.aes-sha2", "rotation_period_msgs": 7 });
	let initial = json!({ "type": "m.room.encryption", "state_key": "", "content": own });
	let room = client
		.create_room(&json!({ "preset": "private_chat", "initial_state": [initial] }))
		.await?;

	let content: Value = services
		.state_accessor
		.room_state_get_content(&room, &StateEventType::RoomEncryption, "")
		.await?;

	assert_eq!(content, own, "the server's default must not displace the client's event");

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn versions(services: &Services, base: &str) -> Result<Value> {
	let versions = services
		.client
		.clients
		.default
		.get(format!("{base}/_matrix/client/versions"))
		.send()
		.await?
		.json()
		.await?;

	Ok(versions)
}

async fn check_features(services: &Services, base: &str, enabled: bool) -> Result {
	let client = &services.client.clients.default;
	let versions = versions(services, base).await?;
	let features = &versions["unstable_features"];

	assert_eq!(features["org.matrix.simplified_msc3575"], true, "{versions}");
	assert_eq!(features["org.matrix.msc4538"], true, "{versions}");

	UNSERVED_FEATURES
		.into_iter()
		.chain(FORCED_ENCRYPTION_FEATURES)
		.for_each(|feature| {
			assert_eq!(features.get(feature), None, "{feature}: {versions}");
		});

	for feature in OIDC_FEATURES {
		let advertised = features.get(feature).and_then(Value::as_bool);

		assert_eq!(advertised, enabled.then_some(true), "{feature}: {versions}");
	}

	// MSC4284 defines no unstable flag and landed in v1.18, so the knob has no say.
	assert_eq!(services.config.rooms.policy_server.enable, enabled, "knob applied");
	assert_eq!(features.get("org.matrix.msc4284"), None, "{versions}");

	let metadata = client
		.get(format!("{base}/_matrix/client/v1/auth_metadata"))
		.send()
		.await?;

	assert_eq!(metadata.status().is_success(), enabled, "{metadata:?}");

	// MSC2965 discarded the stable `auth_issuer` path; only the unstable one is served.
	let issuer = client
		.get(format!("{base}/_matrix/client/v1/auth_issuer"))
		.send()
		.await?;

	assert_eq!(issuer.status(), StatusCode::NOT_FOUND, "{issuer:?}");

	let error: Value = issuer.json().await?;

	assert_eq!(error["errcode"], "M_UNRECOGNIZED", "{error}");

	Ok(())
}
