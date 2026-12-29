use std::{
	collections::BTreeMap,
	iter::{empty, once},
	time::Duration,
};

use ruma::{
	CanonicalJsonObject, MilliSecondsSinceUnixEpoch, RoomVersionId, ServerName,
	ServerSigningKeyId, UserId,
	api::federation::discovery::ServerSigningKeys,
	room_id, server_name,
	signatures::{Ed25519KeyPair, Verified, sign_event},
	user_id,
};
use serde_json::{Value, from_value, json, to_value, value::to_raw_value};
use tokio::time::timeout;
use tuwunel_core::{Result, at, config::Figment};
use tuwunel_matrix::room_version::rules;

use super::{
	Source::{Notary, Origin},
	key_exists,
	keypair::{KEY, init},
	merge_keys,
	request::{NotaryBatch, split_batch},
	take_current_key,
};
use crate::test_utils::{
	alice, bob, fixture, key_pair, member_event, public_room, remote_key, remote_signed, signed,
	with_field,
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

/// A stored keypair that does not decode fails the load and stays stored.
///
/// A new keypair would change the server's signing identity, so the stored
/// one is never replaced.
#[tokio::test]
async fn an_undecodable_keypair_fails_and_stays_stored() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let global = &services.db["global"];
	let (_, verify_keys) = init(&services.db)?;

	// A UTF-8 version and a separator, so the row reaches the DER decoder.
	let planted = b"planted\xFFnot a der";

	assert!(
		verify_keys.contains_key(services.server_keys.active_key_id()),
		"the stored keypair loads"
	);

	global.insert(KEY, planted);

	assert!(init(&services.db).is_err(), "an undecodable keypair fails");
	assert_eq!(&*global.get_blocking(KEY)?, planted, "and stays stored");

	Ok(())
}

/// A notary request is split into batches of the configured size.
///
/// A size of zero counts as one, the batches together ask for exactly the
/// servers of the request, and a request for nothing has no batch.
#[test]
fn a_notary_request_is_split_by_the_configured_size() {
	let batch: NotaryBatch =
		[server_name!("a.test"), server_name!("b.test"), server_name!("c.test")]
			.into_iter()
			.map(|server| (server.to_owned(), BTreeMap::new()))
			.collect();

	for (size, expected) in [
		(0, &[1, 1, 1][..]),
		(1, &[1, 1, 1]),
		(2, &[2, 1]),
		(3, &[3]),
		(192, &[3]),
		(usize::MAX, &[3]),
	] {
		// Bounded, so a split that never ends fails here.
		let batches: Vec<NotaryBatch> = split_batch(batch.clone(), size).take(8).collect();
		let sizes: Vec<usize> = batches.iter().map(BTreeMap::len).collect();
		let servers = batches.iter().flat_map(BTreeMap::keys);
		let empty = split_batch(NotaryBatch::new(), size)
			.take(8)
			.count();

		assert_eq!(sizes, expected, "size {size}");
		assert!(servers.eq(batch.keys()), "size {size} asks for other servers");
		assert_eq!(empty, 0, "size {size} makes a batch of nothing");
	}
}

/// Every trusted server is asked for a missing key, though the configured batch
/// size and concurrency are zero.
///
/// With nothing missing none is asked.
#[tokio::test]
async fn a_notary_is_asked_whatever_the_batch_settings() -> Result {
	let notaries = [server_name!("127.0.0.1:6"), server_name!("127.0.0.1:7")];
	let config = Figment::new()
		.merge(("network.http.ip_range_denylist", Vec::<String>::new()))
		.merge(("federation.keys.trusted_servers", notaries))
		.merge(("federation.keys.only_query_trusted_servers", true))
		.merge(("federation.keys.trusted_server_batch_size", 0))
		.merge(("federation.keys.trusted_server_batch_concurrency", 0));

	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let server_keys = &services.server_keys;
	let nothing = server_keys.acquire_notary(empty()).await;

	assert!(nothing.is_empty(), "nothing was asked for");

	for notary in notaries {
		let asked = services
			.federation
			.peer_has_failures(notary)
			.await;

		assert!(!asked, "{notary} was asked for nothing");
	}

	let event = json!({
		"signatures": {
			"a.test": { "ed25519:key": "" },
			"b.test": { "ed25519:key": "" },
			"c.test": { "ed25519:key": "" },
		},
	});

	let event = to_raw_value(&event)?;
	let acquisition = server_keys.acquire_events_pubkeys(once(&event));

	timeout(Duration::from_secs(30), acquisition)
		.await
		.expect("the acquisition ends");

	for notary in notaries {
		let asked = services
			.federation
			.peer_has_failures(notary)
			.await;

		assert!(asked, "{notary} was not asked");
	}

	Ok(())
}

/// Fetched keys join the ones stored for their server.
///
/// They start a new document when none is stored or the stored one does not
/// decode.
#[tokio::test]
async fn fetched_keys_join_the_stored_document() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let server_keys = &fixture.services.server_keys;
	let remote = server_name!("remote.test");
	let damaged = server_name!("damaged.test");
	let held = |server, key_id| server_keys.verify_key_exists(server, key_id);
	let [first, second] = key_ids()?;

	server_keys
		.add_signing_keys(document(remote, first)?, Origin)
		.await?;

	server_keys
		.add_signing_keys(document(remote, second)?, Origin)
		.await?;

	assert!(held(remote, first).await, "the key stored first stays");
	assert!(held(remote, second).await, "the key fetched later joins it");

	server_keys
		.db
		.server_signingkeys
		.insert(damaged, b"{");

	server_keys
		.add_signing_keys(document(damaged, first)?, Origin)
		.await?;

	assert!(held(damaged, first).await, "an undecodable document is replaced");

	Ok(())
}

/// A key is stored as current or retired, never both, and stays held either
/// way.
///
/// Only its owner takes a retired key back into use. A notary lists documents
/// of different ages in any order, so none of them does.
#[test]
fn a_key_is_current_or_retired_never_both() -> Result {
	let remote = server_name!("remote.test");
	let [key_id, other] = key_ids()?;
	let current = || document(remote, key_id);
	let replaced = || retiring(document(remote, other)?, key_id);
	let listed_twice = || retiring(document(remote, key_id)?, key_id);
	let cases = [
		("retired by its owner", vec![(current()?, Origin), (replaced()?, Origin)], false),
		("taken back", vec![(replaced()?, Origin), (current()?, Origin)], true),
		("a notary, old first", vec![(current()?, Notary), (replaced()?, Notary)], false),
		("a notary, old last", vec![(replaced()?, Notary), (current()?, Notary)], false),
		("listed twice", vec![(listed_twice()?, Origin)], false),
	];

	for (case, documents, in_use) in cases {
		let stored = ServerSigningKeys::new(remote.to_owned(), MilliSecondsSinceUnixEpoch::now());
		let stored = documents
			.into_iter()
			.fold(stored, |stored, (document, source)| {
				merge_keys(stored, document.verify_keys, document.old_verify_keys, source)
			});

		assert_eq!(stored.verify_keys.contains_key(key_id), in_use, "{case}");
		assert_eq!(stored.old_verify_keys.contains_key(key_id), !in_use, "{case}");
		assert!(key_exists(&stored, key_id), "{case}: not held");
	}

	let from_before = take_current_key(listed_twice()?, key_id);

	assert!(from_before.is_none(), "stored both ways by an earlier version");

	Ok(())
}

fn retiring(
	document: ServerSigningKeys,
	key_id: &ServerSigningKeyId,
) -> Result<ServerSigningKeys> {
	let retired = json!({ key_id.as_str(): { "key": "AAAA", "expired_ts": 1 } });
	let document = with_field(to_value(document)?, "old_verify_keys", retired);

	Ok(from_value(document)?)
}

/// A notary's answer is cached only for the servers it was asked about.
///
/// Every document naming such a server counts, though the first one holds all
/// the keys that were missing.
#[tokio::test]
async fn a_notary_answer_is_cached_only_for_the_servers_asked_about() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let server_keys = &fixture.services.server_keys;
	let asked = server_name!("asked.test");
	let stray = server_name!("stray.test");
	let held = |server, key_id| server_keys.verify_key_exists(server, key_id);
	let [first, second] = key_ids()?;
	let missing = BTreeMap::from([(asked.to_owned(), vec![first.to_owned()])]);
	let answer = [document(stray, first)?, document(asked, first)?, document(asked, second)?];

	let missing = server_keys
		.acquire_notary_result(missing, answer)
		.await;

	assert!(!held(stray, first).await, "a server not asked about");
	assert!(held(asked, first).await, "the missing key");
	assert!(held(asked, second).await, "a further document for the same server");
	assert!(missing.is_empty(), "nothing is missing any more: {missing:?}");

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

	let ours = services.globals.server_name();
	let unsigned = third_party_invite(bob())?;
	let signed = signed_as(ours, services.server_keys.keypair(), unsigned.clone())?;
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

/// A retired key still verifies the events its server signed with it.
///
/// Nothing is fetched for them.
#[tokio::test]
async fn a_retired_key_still_verifies_events() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let server_keys = &services.server_keys;
	let room_id = room_id!("!retired:localhost");
	let remote = server_name!("remote.test");
	let mallory = user_id!("@mallory:remote.test");
	let key = remote_key(services, remote)?;
	let key_id = format!("ed25519:{}", key.version());
	let key_id = <&ServerSigningKeyId>::try_from(key_id.as_str())?;
	let [_, successor] = key_ids()?;
	let stored = to_value(server_keys.signing_keys_for(remote).await?)?;
	let public_key = &stored["verify_keys"][key_id.as_str()]["key"];
	let retired = json!({ key_id: { "key": public_key, "expired_ts": 1 } });
	let replaced = to_value(document(remote, successor)?)?;
	let replaced = with_field(replaced, "old_verify_keys", retired);

	server_keys
		.add_signing_keys(from_value(replaced)?, Origin)
		.await?;

	let stored = server_keys.signing_keys_for(remote).await?;

	assert!(take_current_key(stored, key_id).is_none(), "the key is retired");

	let [(create_id, _), _, (rules_id, _)] = public_room(services, room_id)?;
	let join = member_event(room_id, mallory, "join", &create_id, &rules_id);
	let (_, join) = remote_signed(remote, &key, &RoomVersionId::V11, join)?;
	let verified = server_keys
		.validate_and_add_event_id_no_fetch(&to_raw_value(&join)?, &RoomVersionId::V11)
		.await
		.map(at!(2))?;

	assert_eq!(verified, Verified::All);

	Ok(())
}

/// A signature by a key not held here is skipped, and the key is not fetched.
///
/// Each server whose signature the event needs must still have signed with a
/// key that is held, and a bad signature by a held key fails the event. The
/// check that may fetch asks only for a server none of whose listed keys is
/// held.
#[tokio::test]
async fn a_signature_by_an_unheld_key_is_skipped_without_a_fetch() -> Result {
	let config = Figment::new()
		.merge(("network.http.ip_range_denylist", Vec::<String>::new()))
		.merge(("federation.keys.trusted_servers", Vec::<String>::new()));

	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let server_keys = &services.server_keys;
	let room_id = room_id!("!unheld:localhost");
	let remote = server_name!("127.0.0.1:6");
	let mallory = user_id!("@mallory:127.0.0.1:6");
	let held = &remote_key(services, remote)?;
	let unheld = &key_pair("policy_server")?;
	let forged = &key_pair(held.version())?;
	let [(create_id, _), _, (rules_id, _)] = public_room(services, room_id)?;
	let join = |user_id| member_event(room_id, user_id, "join", &create_id, &rules_id);
	let signed_by = |event: Value, keys: &[&Ed25519KeyPair]| {
		keys.iter().try_fold(event, |event, key| {
			remote_signed(remote, key, &RoomVersionId::V11, event).map(at!(1))
		})
	};

	let verify = async |event: &Value, version: RoomVersionId| {
		server_keys
			.validate_and_add_event_id_no_fetch(&to_raw_value(event)?, &version)
			.await
			.map(at!(2))
	};

	let joined = signed_by(join(mallory), &[held, unheld])?;
	let verified = verify(&joined, RoomVersionId::V11).await?;

	assert_eq!(verified, Verified::All, "the sender's server signed with both keys");

	let content = json!({ "membership": "join", "join_authorised_via_users_server": mallory });
	let restricted = with_field(join(alice()), "content", content);
	let (_, authorised) = signed(services, &RoomVersionId::V11, restricted)?;
	let restricted = signed_by(authorised.clone(), &[held, unheld])?;
	let verified = verify(&restricted, RoomVersionId::V11).await?;

	assert_eq!(verified, Verified::All, "the authorising server signed with both keys");

	let invite = signed_as(remote, held, third_party_invite(mallory)?)?;
	let invite = to_value(signed_as(remote, unheld, invite)?)?;
	let verified = verify(&invite, RoomVersionId::V10).await?;

	assert_eq!(verified, Verified::Signatures, "the redacted form is signed with both keys");

	let unknown = signed_by(join(mallory), &[unheld])?;
	let refused = verify(&unknown, RoomVersionId::V11).await;

	assert!(refused.is_err(), "signed with the unheld key only: {refused:?}");

	let bad = signed_by(join(mallory), &[forged, unheld])?;
	let refused = verify(&bad, RoomVersionId::V11).await;

	assert!(refused.is_err(), "a bad signature by the held key: {refused:?}");

	let federation = &services.federation;
	let version = Some(&RoomVersionId::V11);
	let joined = from_value(joined)?;
	let verified = server_keys.verify_event(&joined, version).await?;

	assert_eq!(verified, Verified::All, "the check that may fetch agrees");
	assert!(!federation.peer_has_failures(remote).await, "no key is fetched");

	// The fetch fails and is recorded, so its absence above is evidence.
	let unheld_only = from_value(signed_by(authorised, &[unheld])?)?;
	let refused = server_keys
		.verify_event(&unheld_only, version)
		.await;

	assert!(refused.is_err(), "the authorising server's key is not held: {refused:?}");
	assert!(federation.peer_has_failures(remote).await, "a fetch is recorded");

	Ok(())
}

fn key_ids() -> Result<[&'static ServerSigningKeyId; 2]> {
	Ok(["ed25519:first".try_into()?, "ed25519:second".try_into()?])
}

/// The key document of `server`, holding one current key.
///
/// The key itself is arbitrary, since these tests look keys up only by ID.
fn document(server: &ServerName, key_id: &ServerSigningKeyId) -> Result<ServerSigningKeys> {
	let document = json!({
		"server_name": server,
		"valid_until_ts": 0,
		"verify_keys": { key_id.as_str(): { "key": "AAAA" } },
		"old_verify_keys": {},
		"signatures": {},
	});

	Ok(from_value(document)?)
}

/// Builds an unsigned third-party invite of a remote user from `sender`, with a
/// wrong content hash.
///
/// Once redaction leaves a plain invite, only a signature of the sender's
/// server can vouch for it.
fn third_party_invite(sender: &UserId) -> Result<CanonicalJsonObject> {
	let invitee = "@carol:remote.test";
	let event = json!({
		"type": "m.room.member",
		"state_key": invitee,
		"sender": sender,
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

/// Signs a version 10 event as `origin`, its content hash left as it is.
///
/// The signature covers the redacted form, so it holds whether or not the hash
/// matches.
fn signed_as(
	origin: &ServerName,
	key: &Ed25519KeyPair,
	mut event: CanonicalJsonObject,
) -> Result<CanonicalJsonObject> {
	let redaction = rules(&RoomVersionId::V10)?.redaction;

	sign_event(origin.as_str(), key, &mut event, &redaction)?;

	Ok(event)
}
