use ruma::{
	CanonicalJsonObject, RoomVersionId, ServerSigningKeyId, server_name,
	signatures::{Verified, sign_event},
};
use serde_json::{Value, from_value, json, to_value};
use tuwunel_core::{Result, config::Figment};
use tuwunel_matrix::room_version::rules;

use crate::{
	Services,
	test_utils::{bob, fixture, remote_key, with_field},
};

/// Only this server's active key is held without a stored copy.
///
/// Another key ID of ours, and our active key ID under another server's name,
/// both still need one.
#[tokio::test]
async fn only_the_active_local_key_is_held_without_a_stored_copy() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let server_keys = &fixture.services.server_keys;
	let held = |server, key_id| server_keys.verify_key_exists(server, key_id);
	let ours = fixture.services.globals.server_name();
	let active = server_keys.active_key_id();
	let retired = <&ServerSigningKeyId>::try_from("ed25519:retired")?;
	let remote = server_name!("remote.test");

	assert!(held(ours, active).await, "our active key");
	assert!(!held(ours, retired).await, "our retired key");
	assert!(!held(remote, active).await, "a remote's key");

	Ok(())
}

/// A third-party invite whose content hash fails needs its sender's signature
/// when redaction leaves a plain invite.
///
/// Before room version 11 redaction drops `third_party_invite`, and the event
/// is then authorised as a plain invite from its sender. From version 11 the
/// invite's `signed` part survives, so the event stays exempt.
#[tokio::test]
async fn hash_failing_third_party_invite_needs_its_sender_signature() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let verify = async |event: &CanonicalJsonObject, version: RoomVersionId| {
		services
			.server_keys
			.verify_event(event, Some(&version))
			.await
	};

	let unsigned = third_party_invite()?;
	let signed = signed_by_us(services, unsigned.clone())?;
	let refused = verify(&unsigned, RoomVersionId::V10).await;

	assert!(refused.is_err(), "unsigned in version 10: {refused:?}");

	let verified = verify(&signed, RoomVersionId::V10).await?;

	assert_eq!(verified, Verified::Signatures, "signed in version 10");

	let verified = verify(&unsigned, RoomVersionId::V11).await?;

	assert_eq!(verified, Verified::Signatures, "unsigned in version 11");

	Ok(())
}

/// The check acquisition makes and the keys verification loads agree on which
/// stored keys are held.
///
/// Both accept current and retired keys, and refuse a key listed by a document
/// that does not decode. Were such a key reported as held, acquisition would
/// never fetch the document that replaces it.
#[tokio::test]
async fn acquisition_and_verification_agree_on_the_held_keys() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let server_keys = &services.server_keys;
	let remote = server_name!("remote.test");
	let key = remote_key(services, remote)?;
	let key_id = format!("ed25519:{}", key.version());
	let key_id = <&ServerSigningKeyId>::try_from(key_id.as_str())?;
	let current = to_value(server_keys.signing_keys_for(remote).await?)?;
	let public_key = &current["verify_keys"][key_id.as_str()]["key"];
	let old_keys = json!({ key_id: { "key": public_key, "expired_ts": 1 } });
	let retired = with_field(current.clone(), "old_verify_keys", old_keys);
	let retired = with_field(retired, "verify_keys", json!({}));
	let undecodable = with_field(current.clone(), "valid_until_ts", json!("never"));
	let held_in = async |document: &Value| {
		services.db["server_signingkeys"].insert(remote.as_bytes(), document.to_string());

		let loaded = server_keys.verify_keys_for(remote).await;
		let exists = server_keys
			.verify_key_exists(remote, key_id)
			.await;

		(exists, loaded.contains_key(key_id))
	};

	assert_eq!(held_in(&current).await, (true, true), "a current key");
	assert_eq!(held_in(&retired).await, (true, true), "a retired key");
	assert_eq!(held_in(&undecodable).await, (false, false), "an undecodable document");

	Ok(())
}

/// A third-party invite of a remote user from `@bob:localhost`, carrying a
/// wrong content hash and no signatures.
///
/// Its sender is local, so once redaction leaves a plain invite only this
/// server's signature can vouch for it.
fn third_party_invite() -> Result<CanonicalJsonObject> {
	let invitee = "@carol:remote.test";
	let event = json!({
		"type": "m.room.member",
		"state_key": invitee,
		"sender": bob(),
		"room_id": "!room:localhost",
		"content": {
			"membership": "invite",
			"third_party_invite": {
				"display_name": "carol",
				"signed": { "mxid": invitee, "token": "token", "signatures": {} },
			},
		},
		"origin_server_ts": 1,
		"depth": 1,
		"prev_events": [],
		"auth_events": [],
		"hashes": { "sha256": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA" },
		"signatures": {},
	});

	Ok(from_value(event)?)
}

/// Signs a version 10 event with this server's key, its content hash left as
/// it is.
///
/// The signature covers the redacted form, so it holds whether or not the hash
/// matches.
fn signed_by_us(
	services: &Services,
	mut event: CanonicalJsonObject,
) -> Result<CanonicalJsonObject> {
	let redaction = rules(&RoomVersionId::V10)?.redaction;
	let origin = services.globals.server_name().as_str();

	sign_event(origin, services.server_keys.keypair(), &mut event, &redaction)?;

	Ok(event)
}
