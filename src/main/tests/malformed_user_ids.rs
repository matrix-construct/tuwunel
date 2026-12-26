#![cfg(test)]

//! Users whose IDs break the grammar, on a booted server.
//!
//! A peer the test plays has two users. One ID holds a space, which no room
//! version's grammar allows; the other's capital is allowed for old accounts.

use serde_json::{Map, Value, from_str, from_value, json, value::to_raw_value};
use tuwunel_core::{
	Result, err, implement,
	itertools::Itertools,
	ruma::{
		CanonicalJsonObject, MilliSecondsSinceUnixEpoch, OwnedEventId, OwnedRoomId, OwnedUserId,
		RoomId, ServerName, TransactionId, UserId,
		api::{
			OutgoingRequest,
			federation::{
				authentication::ServerSignatures,
				membership::{
					create_join_event::v2::Request as JoinRequest,
					prepare_join_event::v1::Request as MakeJoinRequest,
				},
				transactions::send_transaction_message::v1::Request as TransactionRequest,
			},
			path_builder::SinglePath,
		},
		events::StateEventType,
		signatures::{Ed25519KeyPair, hash_and_sign_event},
	},
};
use tuwunel_matrix::{event::gen_event_id, room_version::rules};
use tuwunel_service::{Services, membership::Join};

use self::{
	account::account,
	client::{Client, PASSWORD, field, register_account},
	e2ee_lists::e2ee_device_lists,
	federation::send_as,
	fixture::boot,
	origin::{Origin, origin},
	sync::joined_room,
};

mod client;

#[expect(dead_code)] // Only `send_as` is used here.
mod federation;

mod fixture;
mod sliding_sync;

#[path = "client/account.rs"]
mod account;

#[expect(dead_code)] // Only the sliding sync request is used from the add-on.
#[path = "client/e2ee.rs"]
mod e2ee;

#[expect(dead_code)] // Both lists are read whole here.
#[path = "client/device_lists.rs"]
mod e2ee_lists;

#[path = "client/get.rs"]
mod get;

#[expect(dead_code)] // Only the direct actions are used from the add-on.
#[path = "client/membership.rs"]
mod membership;

#[path = "fixture/origin.rs"]
mod origin;

#[expect(dead_code)] // Only the origin's key helpers are used here.
#[path = "fixture/server_keys.rs"]
mod server_keys;

#[expect(dead_code)] // Its stubs need neither the shared options nor a name.
#[path = "fixture/stub.rs"]
mod stub;

#[path = "client/sync.rs"]
mod sync;

const OWNER_TOKEN: &str = "malformed-user-ids-owner-access-token";
const SIGNING_KEY: &str = "bWFsZm9ybWVkIHVzZXIgaWRzIG1hc3RlciBrZXkgMDE";

/// The peer's two users and the room of this server they join.
///
/// The owner reads what this server's clients are told of them.
struct Room<'a> {
	services: &'a Services,
	base: &'a str,
	owner: &'a Client<'a>,
	peer: &'a ServerName,
	key: &'a Ed25519KeyPair,
	id: OwnedRoomId,

	malformed: OwnedUserId,
	historical: OwnedUserId,
}

type Users = Vec<String>;

#[derive(Debug, PartialEq)]
struct Told {
	typing: Users,
	receipts: Users,
	presence: Users,
}

/// One round of each sync.
///
/// Both start where the round before them ended.
struct Synced {
	legacy: Value,
	sliding: Value,
}

/// A malformed user ID of another server reaches clients in events alone.
///
/// Both of the peer's users join, and the timeline shows both. What the peer
/// then sends outside of events is taken for the historical ID only, and the
/// device lists of both syncs name that one alone. An account of this server
/// keeps its place in the lists whatever its ID.
#[test]
fn malformed_user_ids_stay_out_of_updates() -> Result {
	let presence = ["presence.allow_incoming=true"];

	boot("malformed-user-ids", origin::OPTIONS.into_iter().chain(presence), exercise)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	let (owner_id, owner) = account(services, base, "owner", OWNER_TOKEN).await?;
	let ours = register_account(services, "our own", PASSWORD).await?;
	let Origin { name: peer, key, stub: _stub } = origin(services).await?;
	let encryption = json!({
		"type": "m.room.encryption",
		"state_key": "",
		"content": { "algorithm": "m.megolm.v1.aes-sha2" },
	});

	let id = owner
		.create_room(&json!({ "preset": "public_chat", "initial_state": [encryption] }))
		.await?;

	let user = |localpart| UserId::parse_with_server_name(localpart, &peer);
	let room = Room {
		malformed: user("bad name")?,
		historical: user("Upper")?,
		services,
		base,
		owner: &owner,
		peer: &peer,
		key: &key,
		id,
	};

	let (since, pos) = room.synced(None).await?.tokens()?;
	let events = [room.join(&room.malformed).await?, room.join(&room.historical).await?];

	services
		.membership
		.join(Join {
			sender_user: &ours,
			room_id: &room.id,
			orig_room_id: None,
			reason: None,
			servers: &[],
			is_appservice: false,
			extra_content: None,
		})
		.await?;

	let joined = room.synced(Some((&since, &pos))).await?;

	room.told_of_events(&joined, &events)?;

	let listed = vec![room.historical.to_string(), ours.to_string()];

	assert_eq!(joined.listed("changed"), [listed.clone(), listed.clone()], "after the joins");

	let (since, pos) = joined.tokens()?;

	room.send_updates(&owner_id).await?;

	let updated = room.synced(Some((&since, &pos))).await?;
	let (until, _) = updated.tokens()?;
	let alone = vec![room.historical.to_string()];
	let told = Told {
		typing: alone.clone(),
		receipts: alone.clone(),
		presence: alone.clone(),
	};

	assert_eq!(updated.told(&room.id, room.peer)?, told);
	assert_eq!(room.keys_changed(&since, &until).await?, alone, "a device list update");

	room.send_signing_keys().await?;

	let (since, (until, pos)) = (until, room.synced(None).await?.tokens()?);

	assert_eq!(room.keys_changed(&since, &until).await?, alone, "a signing key update");

	for user_id in [&room.malformed, &room.historical, &ours] {
		owner.act_on(&room.id, "kick", user_id).await?;
	}

	let left = room.synced(Some((&until, &pos))).await?;

	assert_eq!(left.listed("left"), [listed.clone(), listed], "after the kicks");

	Ok(())
}

#[implement(Room, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn synced(&self, since: Option<(&str, &str)>) -> Result<Synced> {
	let query = since
		.map(|(since, _)| format!("&since={since}"))
		.unwrap_or_default();

	let legacy = self
		.owner
		.get(&format!("sync?timeout=0{query}"))
		.await?;

	let sliding = self
		.owner
		.sync_e2ee(since.map(|(_, pos)| pos), &json!([["m.room.topic", ""]]))
		.await?;

	Ok(Synced { legacy, sliding })
}

/// Has a user of the peer join over the federation routes.
///
/// The peer completes and signs the template, as a joining server does.
#[implement(Room, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn join(&self, user_id: &UserId) -> Result<OwnedEventId> {
	let version = self
		.services
		.state
		.get_room_version(&self.id)
		.await?;

	let mut request = MakeJoinRequest::new(self.id.clone(), user_id.to_owned()); // non_exhaustive

	request.ver = vec![version.clone()];

	let template = self.send(request).await?;
	let mut event: CanonicalJsonObject = from_value(template["event"].clone())?;

	hash_and_sign_event(self.peer.as_str(), self.key, &mut event, &rules(&version)?.redaction)
		.map_err(|e| err!("sign the join of {user_id}: {e}"))?;

	let event_id = gen_event_id(&event, &version)?;
	let request = JoinRequest::new(self.id.clone(), event_id.clone(), to_raw_value(&event)?);

	self.send(request).await?;

	Ok(event_id)
}

/// Sends typing, a receipt, presence and a device update for both users.
///
/// The two get the same updates, so only the ID can tell them apart.
#[implement(Room, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn send_updates(&self, read: &UserId) -> Result {
	let event_id = self
		.services
		.state_accessor
		.room_state_get_id(&self.id, &StateEventType::RoomMember, read.as_str())
		.await?;

	let receipt = json!({ "data": { "ts": 1 }, "event_ids": [event_id] });
	let present = |user| json!({ "user_id": user, "presence": "online", "last_active_ago": 1 });

	let users = [&self.malformed, &self.historical];
	let typing = users.map(|user| {
		edu("m.typing", &json!({ "room_id": self.id, "user_id": user, "typing": true }))
	});

	let devices = users.map(|user| {
		edu(
			"m.device_list_update",
			&json!({ "user_id": user, "device_id": "DEVICE", "stream_id": 1, "prev_id": [] }),
		)
	});

	let receipts = json!({
		(self.id.as_str()): {
			"m.read": {
				(self.malformed.as_str()): receipt,
				(self.historical.as_str()): receipt,
			},
		},
	});

	let together = [
		edu("m.receipt", &receipts),
		edu("m.presence", &json!({ "push": users.map(present) })),
	];

	self.send_edus(typing.into_iter().chain(devices).chain(together))
		.await
}

#[implement(Room, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn send_signing_keys(&self) -> Result {
	let updates = [&self.malformed, &self.historical].map(|user| {
		let signing_key = json!({
			"user_id": user,
			"usage": ["master"],
			"keys": { (format!("ed25519:{SIGNING_KEY}")): SIGNING_KEY },
		});

		edu("m.signing_key_update", &json!({ "user_id": user, "master_key": signing_key }))
	});

	self.send_edus(updates).await
}

#[implement(Room, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn send_edus<Edus>(&self, edus: Edus) -> Result
where
	Edus: IntoIterator<Item = Value>,
{
	let now = MilliSecondsSinceUnixEpoch::now();
	let origin = self.peer.to_owned();
	let mut request = TransactionRequest::new(TransactionId::new(), origin, now); // non_exhaustive

	request.edus = edus
		.into_iter()
		.map(from_value)
		.collect::<Result<_, _>>()?;

	self.send(request).await.map(drop)
}

#[implement(Room, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn send<T>(&self, request: T) -> Result<Value>
where
	T: OutgoingRequest<Authentication = ServerSignatures, PathBuilder = SinglePath>,
{
	let (status, body) = send_as(self.services, self.base, self.peer, self.key, request).await?;

	assert_eq!(status, 200, "{body}");

	Ok(from_str(&body)?)
}

/// The peer's users whose keys changed between two sync tokens.
///
/// The server keeps a row for each update it took, whatever a sync leaves out.
#[implement(Room, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn keys_changed(&self, since: &str, until: &str) -> Result<Users> {
	let answer = self
		.owner
		.get(&format!("keys/changes?from={since}&to={until}"))
		.await?;

	let changed = texts(&answer["changed"]);

	Ok(changed)
}

#[implement(Room, params = "<'_>")]
fn told_of_events(&self, synced: &Synced, joins: &[OwnedEventId]) -> Result {
	let timeline = &joined_room(&synced.legacy, &self.id)?["timeline"]["events"];
	let all_shown = joins
		.iter()
		.all(|join| items(timeline).any(|event| event["event_id"].eq(join.as_str())));

	assert!(all_shown, "a join is missing: {timeline}");

	Ok(())
}

/// The tokens the next round starts from, the legacy sync's first.
#[implement(Synced)]
fn tokens(&self) -> Result<(String, String)> {
	let since = field(&self.legacy, "next_batch")?;
	let pos = field(&self.sliding, "pos")?;

	Ok((since.to_owned(), pos.to_owned()))
}

#[implement(Synced)]
fn listed(&self, list: &str) -> [Users; 2] {
	[&self.legacy["device_lists"], e2ee_device_lists(&self.sliding)]
		.map(|lists| texts(&lists[list]))
}

/// The peer's users the legacy sync names outside of events.
///
/// The owner's own receipts and presence are none of the peer's doing.
#[implement(Synced)]
fn told(&self, room_id: &RoomId, peer: &ServerName) -> Result<Told> {
	let ephemeral = &joined_room(&self.legacy, room_id)?["ephemeral"]["events"];
	let content = |kind: &'static str| {
		items(ephemeral)
			.filter(move |event| event["type"].eq(kind))
			.map(|event| &event["content"])
	};

	let of_peer = |user: &str| user.ends_with(peer.as_str());
	let receipts = content("m.receipt")
		.filter_map(Value::as_object)
		.flat_map(Map::values)
		.filter_map(|event| event["m.read"].as_object())
		.flat_map(Map::keys)
		.filter(|user| of_peer(user))
		.cloned()
		.sorted_unstable()
		.collect();

	let presence = items(&self.legacy["presence"]["events"])
		.filter_map(|event| event["sender"].as_str())
		.filter(|user| of_peer(user))
		.map(ToOwned::to_owned)
		.sorted_unstable()
		.collect();

	let typing = content("m.typing")
		.flat_map(|typing| texts(&typing["user_ids"]))
		.collect();

	Ok(Told { typing, receipts, presence })
}

fn edu(kind: &str, content: &Value) -> Value { json!({ "edu_type": kind, "content": content }) }

/// The texts of a list, in order.
///
/// A repeated one stays, so that a user listed twice fails a comparison.
fn texts(list: &Value) -> Vec<String> {
	items(list)
		.filter_map(Value::as_str)
		.map(ToOwned::to_owned)
		.sorted_unstable()
		.collect()
}

fn items(list: &Value) -> impl Iterator<Item = &Value> { list.as_array().into_iter().flatten() }
