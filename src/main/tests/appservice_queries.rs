#![cfg(test)]

use std::{ops::Range, pin::pin, time::Duration};

use futures::future::join;
use reqwest::{Method, StatusCode};
use serde_json::json;
use tokio::{
	sync::mpsc::unbounded_channel,
	time::{Instant, timeout},
};
use tuwunel_core::{
	Err, Result, implement,
	ruma::{RoomId, UserId},
	utils::future::within,
};
use tuwunel_service::Services;

use self::{
	answered::answered,
	client::{Client, register},
	config::amend,
	federation::send,
	fixture::boot,
	host::Host,
	membership::room_path,
	stand_in::{Creates, Gate, Log, StandIn, expect, next, start},
};

mod client;
mod fixture;

#[expect(dead_code)] // Only a request signed by the server itself is sent.
mod federation;

#[path = "client/answered.rs"]
mod answered;

#[path = "client/refused.rs"]
mod refused;

#[path = "client/event.rs"]
mod event;

#[path = "appservice_queries/aliases.rs"]
mod aliases;

#[path = "appservice_queries/host.rs"]
mod host;

#[path = "client/put.rs"]
mod put;

#[path = "appservice/bridge.rs"]
mod bridge;

#[expect(dead_code)] // The joining bridge user has no client of its own.
#[path = "client/membership.rs"]
mod membership;

#[path = "fixture/config.rs"]
mod config;

#[path = "fixture/expect.rs"]
mod expectation;

#[path = "fixture/plain_stub.rs"]
mod plain_stub;

#[path = "appservice_queries/stand_in.rs"]
mod stand_in;

#[path = "fixture/sign.rs"]
mod sign;

#[path = "fixture/sign_pdu.rs"]
mod sign_pdu;

const HOST_TOKEN: &str = "appservice-queries-host-user-access-token";
const MAKER_TOKEN: &str = "appservice-queries-maker-bridge-as-token";
const MUTE_TOKEN: &str = "appservice-queries-mute-bridge-as-token";

/// A request that needs no answer from a bridge ends within this time.
///
/// A silent bridge delays delivery to itself for ten seconds.
const PROMPT: Duration = Duration::from_secs(5);

/// How long a bridge that never answers holds its own events, in seconds.
///
/// It is given ten seconds to create a user.
const HELD: Range<u64> = 9..13;

/// A bridge is asked about a user it has not created before it gets the event.
///
/// The server asks when it has a member event for the bridge, or an invite from
/// another server, and at no other time. Asking holds up neither the inviter nor
/// another bridge, and a bridge that never answers still gets its events.
#[test]
fn bridges_are_asked_about_users_they_have_not_created() -> Result {
	boot("appservice-queries", ["logging.enable=false"], exercise)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	let user_id = register(services, "host", HOST_TOKEN).await?;
	let client = Client { services, base, token: HOST_TOKEN };
	let host = Host {
		services,
		base,
		client,
		user_id: &user_id,
	};

	let gate = Gate::default();
	let (maker, mut made) = unbounded_channel();
	let (mute, mut muted) = unbounded_channel();
	let creates = Creates {
		http: services.client.clients.default.clone(),
		url: host.client.url("register"),
		token: MAKER_TOKEN,
		gate: gate.clone(),
	};

	let maker = StandIn { log: maker, creates: Some(creates) };
	let mute = StandIn { log: mute, creates: None };
	let _maker = start(services, "maker", MAKER_TOKEN, maker).await?;
	let _mute = start(services, "mute", MUTE_TOKEN, mute).await?;

	let room = &host.public_room().await?;

	host.the_inviter_never_waits(room, &gate, &mut made)
		.await?;

	host.only_unknown_users_are_asked_about(room, &mut made)
		.await?;

	let asked = host
		.a_mute_bridge_holds_up_no_other(room, &mut made, &mut muted)
		.await?;

	host.an_invite_from_another_server_asks_first(&gate, &mut made)
		.await?;

	host.a_lookup_never_asks(room, &mut made).await?;
	host.a_stopped_bridge_is_a_bad_gateway().await?;
	host.a_shared_claim_yields_to_an_exclusive_one()
		.await?;

	let (told, invite) = next(&mut muted).await?;
	let held = told.duration_since(asked).as_secs();

	assert_eq!(invite, "invite of _mute_new");
	assert!(HELD.contains(&held), "the invite was held for {held} seconds");

	Ok(())
}

/// The invite is accepted while its bridge has not yet answered.
///
/// The bridge is told of it after the user exists.
#[implement(Host, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn the_inviter_never_waits(&self, room: &RoomId, gate: &Gate, made: &mut Log) -> Result {
	let closed = gate.lock().await;
	let mut invite = pin!(self.on(room, "invite", "_maker_new"));
	let prompt = timeout(PROMPT, &mut invite).await;

	let asked = expect(made, ["asked about _maker_new"]).await;

	drop(closed);

	match prompt {
		| Ok(invited) => invited?,
		| Err(_) => {
			invite.await.ok();

			return Err!("the inviter waits for the bridge");
		},
	}

	asked?;
	expect(made, ["created _maker_new", "invite of _maker_new"]).await
}

/// We ask a bridge only about its unknown users, on another user's event.
///
/// We skip known users, the bridge's own actions, names outside its namespace and
/// users of other servers.
#[implement(Host, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn only_unknown_users_are_asked_about(&self, room: &RoomId, made: &mut Log) -> Result {
	self.on(room, "kick", "_maker_new").await?;
	expect(made, ["leave of _maker_new"]).await?;

	let ghost = self.user("_maker_ghost")?;
	let bridge = Client { token: MAKER_TOKEN, ..self.client };
	let join = format!("{}?user_id={ghost}", room_path(room, "join"));

	bridge.post(&join, &json!({})).await?;
	expect(made, ["join of _maker_ghost"]).await?;

	self.on(room, "ban", "_maker_banned").await?;

	let created = ["asked about _maker_banned", "created _maker_banned", "ban of _maker_banned"];

	expect(made, created).await?;

	self.on(room, "invite", "nobody").await?;
	expect(made, ["invite of nobody"]).await?;

	let far = UserId::parse("@_maker_far:elsewhere.example")?;

	self.client.act_on(room, "ban", &far).await?;
	expect(made, ["ban of _maker_far"]).await
}

/// A bridge that never answers keeps only its own events waiting.
///
/// Returns the time of the first query.
#[implement(Host, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn a_mute_bridge_holds_up_no_other(
	&self,
	room: &RoomId,
	made: &mut Log,
	muted: &mut Log,
) -> Result<Instant> {
	let started = Instant::now();

	self.on(room, "invite", "_mute_new").await?;
	self.client
		.send_text(room, "first", "anyone there?")
		.await?;

	expect(made, ["invite of _mute_new", "message"]).await?;

	assert!(started.elapsed() < PROMPT, "one bridge waits for the other");

	let (asked, first) = next(muted).await?;

	assert_eq!(first, "asked about _mute_new");
	expect(muted, ["asked about _mute_new", "asked about _mute_new"]).await?;

	Ok(asked)
}

/// We ask before we deliver an invite to a room we are not in.
///
/// The room is not locked while the bridge is asked. We ask nothing about an
/// invite we refuse.
#[implement(Host, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn an_invite_from_another_server_asks_first(&self, gate: &Gate, made: &mut Log) -> Result {
	let room = &self.public_room().await?;

	let welcome = self
		.signed_invite(room, "_maker_far_invited")
		.await?;

	let refused = self.signed_invite(room, "_maker_refused").await?;

	self.client.act(room, "leave").await?;

	let closed = gate.lock().await;
	let asked = async {
		expect(made, ["asked about _maker_far_invited"]).await?;

		let lock = self
			.services
			.event_handler
			.mutex_federation
			.lock(room);

		within(PROMPT, lock, "the room is locked while the bridge is asked").await?;
		drop(closed);
		expect(made, ["created _maker_far_invited", "invite of _maker_far_invited"]).await
	};

	let (invited, asked) = join(send(self.services, self.base, welcome), asked).await;

	asked?;

	let (status, answer) = invited?;

	assert_eq!(status, 200, "{answer}");

	let block = |block| {
		amend(self.services, |mut config| {
			config.rooms.invites.block_non_admin = block;
			config
		})
	};

	block(true)?;

	let (status, answer) = send(self.services, self.base, refused).await?;

	assert_eq!(status, 403, "{answer}");
	block(false).map(drop)
}

/// We ask no bridge when a client looks an unknown user up.
///
/// Receiving the message next confirms that neither the refused invite nor either
/// lookup triggered a query.
#[implement(Host, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn a_lookup_never_asks(&self, room: &RoomId, made: &mut Log) -> Result {
	let user_id = self.user("_maker_unknown")?;
	let profile = self.client.url(&format!("profile/{user_id}"));

	let keys = json!({ "device_keys": { user_id: [] } });
	let profile = self
		.client
		.request(Method::GET, &profile, &json!({}))
		.await?;

	answered(profile, StatusCode::NOT_FOUND).await?;
	self.client.post("keys/query", &keys).await?;
	self.client
		.send_text(room, "second", "still there?")
		.await?;

	expect(made, ["message"]).await
}
