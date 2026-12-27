#![cfg(test)]

use serde_json::{Map, Value, from_str, from_value, json};
use tuwunel_core::{
	Err, Result,
	config::Config,
	implement,
	ruma::{
		DeviceId, OneTimeKeyAlgorithm, OwnedDeviceId, OwnedServerName, OwnedUserId, RoomId,
		UserId,
		api::{
			OutgoingRequest,
			client::device::Device,
			federation::{
				authentication::ServerSignatures,
				device::get_devices::v1::Request as DevicesRequest,
				keys::{
					claim_keys::v1::Request as ClaimRequest, get_keys::v1::Request as KeysRequest,
				},
			},
			path_builder::SinglePath,
		},
		events::room::member::MembershipState,
		room_id,
		serde::{Base64, base64::Standard},
		signatures::Ed25519KeyPair,
		user_id,
	},
};
use tuwunel_service::{
	Services,
	rooms::state_cache::{MembershipUpdate, StrippedRoomState},
};

use self::{
	client::{Client, register},
	config::amend,
	cross_signing::signing_keys,
	federation::send_as,
	fixture::boot,
	origin::{Origin, origin},
	state_cache::membership_update,
	stub::Stub,
};

#[expect(
	dead_code,
	reason = "the shared client harness exposes helpers used by sibling integration tests"
)]
mod client;
#[path = "fixture/config.rs"]
mod config;
#[path = "fixture/cross_signing.rs"]
mod cross_signing;
#[expect(dead_code)] // Only `send_as` is used here.
mod federation;
mod fixture;
#[path = "fixture/origin.rs"]
mod origin;
#[expect(dead_code)] // Only the origin's key helpers are used here.
#[path = "fixture/server_keys.rs"]
mod server_keys;
#[path = "fixture/state_cache.rs"]
mod state_cache;
#[expect(dead_code)] // Its stubs need neither the shared options nor a name.
#[path = "fixture/stub.rs"]
mod stub;

const ALICE_TOKEN: &str = "federation-key-queries-alice-access-token";
const ALGORITHM: &str = "curve25519";
const ONE_TIME_KEYS: u8 = 6;

/// Each peer is a server the test plays.
///
/// It serves its own signing key from a stub that answers until the peer is
/// dropped.
struct Peer<'a> {
	services: &'a Services,
	base: &'a str,
	name: OwnedServerName,
	key: Ed25519KeyPair,
	_stub: Stub,
}

#[derive(Debug, PartialEq)]
struct Answers {
	devices: Value,
	keys: Value,
	claimed: Value,
}

/// Holds what the peers were told while the option was on.
///
/// They are kept together so the test restores the option before it propagates
/// a query error or judges any answer.
struct Observations {
	withheld: Answers,
	absent: Answers,
	keys_kept: bool,
	refused: bool,
	shared: [(&'static str, Answers); 4],
	mixed: Value,
	departed: Answers,
}

/// MSC4263: with `encryption.limit_inbound_federation_key_queries_to_shared_rooms`
/// on, a server learns a local user's devices and keys only while it shares a
/// joined room or a pending invite with that user.
///
/// Any other server is answered as for a user that does not exist, and its
/// claim takes no one-time key. With the option off, a server sharing nothing
/// with the user still gets the user's devices and keys.
#[test]
fn key_queries_answer_only_servers_sharing_a_room() -> Result {
	boot("federation-key-queries", origin::OPTIONS, exercise)
}

async fn exercise(services: &Services, base: &str) -> Result {
	let alice = register(services, "alice", ALICE_TOKEN).await?;
	let device = upload_keys(services, base, &alice).await?;
	let stranger = peer(services, base).await?;

	stranger
		.names_only_what_is_shared(&alice, &device)
		.await?;

	let open = stranger.answers(&alice, &device).await?;
	let nobody = user_id!("@nobody:localhost");
	let open_unknown = stranger.answers(nobody, &device).await?;

	amend(services, |config| with_limit(config, true))?;

	let observations = observe_while_limited(services, base, &stranger, &alice, &device).await;

	amend(services, |config| with_limit(config, false))?;

	let Observations {
		withheld,
		absent,
		keys_kept,
		refused,
		shared,
		mixed,
		departed,
	} = observations?;

	assert_eq!(
		open_unknown.keys["device_keys"],
		json!({nobody.as_str(): {}}),
		"another server's answer leaves an unknown user out"
	);

	assert_answered(&open, &alice, &device, "an unshared server with the option off");
	assert_eq!(withheld, unknown(&alice), "an unshared server learned of an existing user");
	assert_eq!(absent, unknown(nobody), "a nonexistent user's answers changed");
	assert_eq!(
		echoed_as(absent, &alice),
		withheld,
		"an existing user answered unlike a nonexistent one"
	);

	assert!(keys_kept, "an unshared server's claim took a one-time key");
	assert!(refused, "a non-local user was not refused");

	for (sharer, answers) in &shared {
		assert_answered(answers, &alice, &device, sharer);
	}

	let answered = &mixed["device_keys"];

	assert!(answered.get(alice.as_str()).is_some(), "a mixed query dropped a shared user");
	assert!(answered.get(nobody.as_str()).is_none(), "a mixed query kept an unshared user");
	assert_eq!(departed, unknown(&alice), "a room the user left still shared");

	Ok(())
}

/// Collects the answers about Alice while the option is on, from a peer sharing
/// nothing with her and from joined, invited, inviting and departed peers.
///
/// It only gathers the answers; the caller judges them once the option is off
/// again.
// clippy before 1.94 counts awaited futures as stack
#[rustversion::attr(
	before(1.94),
	allow(clippy::allow_attributes, clippy::large_stack_frames)
)]
#[tracing::instrument(level = "debug", skip_all)]
async fn observe_while_limited(
	services: &Services,
	base: &str,
	stranger: &Peer<'_>,
	alice: &UserId,
	device: &DeviceId,
) -> Result<Observations> {
	let nobody = user_id!("@nobody:localhost");
	let carol = user_id!("@carol:localhost");
	let remote = user_id!("@bob:remote.test");
	let keys = one_time_keys(services, alice, device).await;
	let withheld = stranger.answers(alice, device).await?;
	let absent = stranger.answers(nobody, device).await?;
	let keys_kept = one_time_keys(services, alice, device)
		.await
		.eq(&keys);

	let refused = stranger
		.send(KeysRequest::new([(remote.to_owned(), Vec::new())].into()))
		.await
		.is_err_and(|error| error.to_string().starts_with("status 400"));

	let joined = peer(services, base).await?;
	let room_id = room_id!("!joined:localhost");

	seat(services, room_id, alice, MembershipState::Join, None).await?;
	seat(services, room_id, &joined.user("bob")?, MembershipState::Join, None).await?;

	let by_joined = joined.answers(alice, device).await?;
	let requested = [(alice.to_owned(), Vec::new()), (nobody.to_owned(), Vec::new())];
	let mixed = joined
		.send(KeysRequest::new(requested.into()))
		.await?;

	let invitee = peer(services, base).await?;
	let room_id = room_id!("!invitee:localhost");

	seat(services, room_id, alice, MembershipState::Join, None).await?;
	seat(services, room_id, &invitee.user("bob")?, MembershipState::Invite, None).await?;

	let by_invitee = invitee.answers(alice, device).await?;
	let inviter = peer(services, base).await?;
	let room_id = room_id!("!inviter:localhost");
	let invite = invite_from(alice, &inviter.user("bob")?)?;

	seat(services, room_id, alice, MembershipState::Invite, invite).await?;

	let by_inviter = inviter.answers(alice, device).await?;
	let present = peer(services, base).await?;
	let room_id = room_id!("!present:localhost");

	seat(services, room_id, carol, MembershipState::Join, None).await?;
	seat(services, room_id, alice, MembershipState::Invite, invite_from(alice, carol)?).await?;
	seat(services, room_id, &present.user("bob")?, MembershipState::Join, None).await?;

	let by_present = present.answers(alice, device).await?;
	let departing = peer(services, base).await?;
	let room_id = room_id!("!departed:localhost");

	seat(services, room_id, alice, MembershipState::Join, None).await?;
	seat(services, room_id, &departing.user("bob")?, MembershipState::Join, None).await?;
	seat(services, room_id, alice, MembershipState::Leave, None).await?;

	let departed = departing.answers(alice, device).await?;
	let shared = [
		("a joined member", by_joined),
		("an invitee", by_invitee),
		("the inviter", by_inviter),
		("a member of an invited room", by_present),
	];

	Ok(Observations {
		withheld,
		absent,
		keys_kept,
		refused,
		shared,
		mixed,
		departed,
	})
}

/// Uploads keys for Alice's device and her cross-signing keys, and returns the
/// device.
///
/// It uploads a one-time key for every claim the test lets through, plus one,
/// so a claim that should take none always finds one to take.
#[tracing::instrument(level = "debug", skip_all)]
async fn upload_keys(services: &Services, base: &str, alice: &UserId) -> Result<OwnedDeviceId> {
	let (_, device, _) = services
		.users
		.find_from_access_token(ALICE_TOKEN)
		.await?;

	let client = Client { services, base, token: ALICE_TOKEN };
	let one_time_keys: Map<String, Value> = (1..=ONE_TIME_KEYS)
		.map(|seed| (format!("{ALGORITHM}:key{seed}"), json!(encoded(seed))))
		.collect();

	let device_keys = json!({
		"user_id": alice,
		"device_id": device,
		"algorithms": ["m.olm.v1.curve25519-aes-sha2"],
		"keys": {
			format!("curve25519:{device}"): encoded(0),
			format!("ed25519:{device}"): encoded(0),
		},
		"signatures": {},
		"unsigned": {"device_display_name": "Uploaded", "kept": true},
	});

	let upload = json!({"device_keys": device_keys, "one_time_keys": one_time_keys});

	client.post("keys/upload", &upload).await?;

	client
		.post("keys/device_signing/upload", &signing_keys(alice)?)
		.await?;

	Ok(device)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn peer<'a>(services: &'a Services, base: &'a str) -> Result<Peer<'a>> {
	let Origin { name, key, stub } = origin(services).await?;

	Ok(Peer { services, base, name, key, _stub: stub })
}

#[implement(Peer, params = "<'_>")]
fn user(&self, localpart: &str) -> Result<OwnedUserId> {
	Ok(UserId::parse_with_server_name(localpart, &self.name)?)
}

/// A device's name goes out only if it has one and names are shared.
///
/// Both endpoints otherwise leave the field out, and never put the device's ID
/// or a name the client uploaded with its keys in its place. The rest of what
/// it uploaded there stays.
#[implement(Peer, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn names_only_what_is_shared(&self, user_id: &UserId, device: &DeviceId) -> Result {
	let mut answers = Vec::new();
	let cases = [(false, Some("Phone")), (true, Some("Phone")), (true, None), (false, None)];

	for (shared, name) in cases {
		amend(self.services, |config| with_names(config, shared))?;

		let rename = |mut metadata: Device| {
			metadata.display_name = name.map(Into::into);
			(metadata, false)
		};

		self.services
			.users
			.update_device_metadata(user_id, device, rename)
			.await?;

		let devices = self
			.send(DevicesRequest::new(user_id.to_owned()))
			.await?;

		let keys = self
			.send(KeysRequest::new([(user_id.to_owned(), Vec::new())].into()))
			.await?;

		let keys = &keys["device_keys"][user_id.as_str()][device.as_str()];
		let named = |device: &Value| device.get("device_display_name").cloned();
		let listed = &devices["devices"][0];
		let [queried, uploaded] = [&keys["unsigned"], &listed["keys"]["unsigned"]];
		let answer = [listed, queried, uploaded].map(named);
		let expected = name.filter(|_| shared).map(Value::from);

		assert!(keys.is_object(), "the device is missing: {keys}");
		assert_eq!([&queried["kept"], &uploaded["kept"]], [true, true]);
		answers.push(((shared, name), answer, [expected.clone(), expected, None]));
	}

	assert!(
		answers
			.iter()
			.all(|(_, answer, expected)| answer == expected),
		"{answers:#?}"
	);

	Ok(())
}

/// Asks this server about a user through the three endpoints, as the peer.
///
/// The claim names one of the user's devices, which need not exist.
#[implement(Peer, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn answers(&self, user_id: &UserId, device: &DeviceId) -> Result<Answers> {
	let devices = self
		.send(DevicesRequest::new(user_id.to_owned()))
		.await?;

	let keys = self
		.send(KeysRequest::new([(user_id.to_owned(), Vec::new())].into()))
		.await?;

	let algorithm = OneTimeKeyAlgorithm::from(ALGORITHM);
	let claims = [(user_id.to_owned(), [(device.to_owned(), algorithm)].into())].into();
	let claimed = self.send(ClaimRequest::new(claims)).await?;

	Ok(Answers { devices, keys, claimed })
}

#[implement(Peer, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn send<T>(&self, request: T) -> Result<Value>
where
	T: OutgoingRequest<Authentication = ServerSignatures, PathBuilder = SinglePath>,
{
	let (status, body) =
		send_as(self.services, self.base, &self.name, &self.key, request).await?;

	if status != 200 {
		return Err!("status {status}: {body}");
	}

	Ok(from_str(&body)?)
}

fn unknown(user_id: &UserId) -> Answers {
	Answers {
		devices: json!({"user_id": user_id, "stream_id": 0, "devices": []}),
		keys: json!({"device_keys": {}}),
		claimed: json!({"one_time_keys": {}}),
	}
}

/// Returns the answers with the echoed user ID replaced.
///
/// The device list echoes the queried user, so this lets the answers for two
/// users be compared whole.
fn echoed_as(mut answers: Answers, user_id: &UserId) -> Answers {
	answers.devices["user_id"] = json!(user_id);
	answers
}

fn assert_answered(answers: &Answers, user_id: &UserId, device: &DeviceId, sharer: &str) {
	let Answers { devices, keys, claimed } = answers;
	let (user_id, device) = (user_id.as_str(), device.as_str());

	let version = devices["stream_id"].as_u64();

	assert_eq!(devices["devices"][0]["device_id"], device, "{sharer}: missing from `devices`");
	assert!(version.is_some_and(|version| version > 0), "{sharer}: `stream_id` is 0");
	assert!(devices.get("master_key").is_some(), "{sharer}: missing `master_key`");
	assert!(
		devices.get("self_signing_key").is_some(),
		"{sharer}: missing `self_signing_key`"
	);

	let user_keys = &keys["device_keys"][user_id];
	let claimed = &claimed["one_time_keys"][user_id];

	assert!(user_keys.get(device).is_some(), "{sharer}: missing from `device_keys`");
	assert!(
		keys["master_keys"].get(user_id).is_some(),
		"{sharer}: missing from `master_keys`"
	);

	assert!(
		keys["self_signing_keys"].get(user_id).is_some(),
		"{sharer}: missing from `self_signing_keys`"
	);

	assert!(claimed.get(device).is_some(), "{sharer}: missing from `one_time_keys`");
}

/// Writes one membership to the state cache.
///
/// No event backs it. Its count comes from the global counter, whose permit is
/// held until the write lands.
#[tracing::instrument(level = "debug", skip_all)]
async fn seat(
	services: &Services,
	room_id: &RoomId,
	user_id: &UserId,
	membership: MembershipState,
	last_state: StrippedRoomState,
) -> Result {
	let count = services.globals.next_count();

	services
		.state_cache
		.update_membership(MembershipUpdate {
			last_state,
			..membership_update(room_id, user_id, membership, *count)
		})
		.await
}

fn invite_from(invitee: &UserId, sender: &UserId) -> Result<StrippedRoomState> {
	let state = json!([{
		"type": "m.room.member",
		"state_key": invitee,
		"sender": sender,
		"content": {"membership": "invite"},
	}]);

	Ok(Some(from_value(state)?))
}

#[tracing::instrument(level = "debug", skip_all)]
async fn one_time_keys(services: &Services, user_id: &UserId, device: &DeviceId) -> Value {
	let counts = services
		.users
		.count_one_time_keys(user_id, device)
		.await;

	json!(counts)
}

fn with_limit(mut config: Config, on: bool) -> Config {
	config
		.encryption
		.limit_inbound_federation_key_queries_to_shared_rooms = on;

	config
}

fn with_names(mut config: Config, on: bool) -> Config {
	config.profile.allow_device_name_federation = on;
	config
}

fn encoded(seed: u8) -> String { Base64::<Standard>::new(vec![seed; 32]).encode() }
