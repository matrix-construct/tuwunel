#![cfg(test)]

use std::{
	net::TcpListener,
	pin::{Pin, pin},
	sync::{
		Arc, OnceLock,
		atomic::{AtomicBool, Ordering},
	},
	task::{Context, Wake, Waker},
};

use axum::{
	Json, Router,
	extract::State,
	http::{StatusCode, Uri},
	response::{IntoResponse, Response},
};
use futures::{StreamExt, future::ready};
use serde_json::{Value, json};
use tokio::task::coop::unconstrained;
use tuwunel_core::{
	Result,
	ruma::{
		OwnedEventId, OwnedServerName, RoomId, UserId,
		api::client::push::{
			Pusher, PusherIds, PusherInit, PusherKind,
			set_pusher::v3::{PusherAction, Request as SetPusherRequest},
		},
		device_id,
		events::StateEventType,
		push::HttpPusherData,
	},
	utils::u64_from_bytes,
};
use tuwunel_database::{Handle, Map, serialize_key};
use tuwunel_matrix::{PduCount, PduId, RawPduId};
use tuwunel_service::Services;

use self::{
	client::{Client, register},
	fixture::boot,
	stub::{Stub, serve, server_name},
};

mod client;
mod fixture;

#[path = "client/private_room.rs"]
mod private_room;

#[path = "fixture/stub.rs"]
mod stub;

const OWNER_TOKEN: &str = "knock-fallback-owner-access-token";
const KNOCKER_TOKEN: &str = "knock-fallback-knocker-access-token";
const MAKE_KNOCK: &str = "/make_knock/";
const SEND_KNOCK: &str = "/send_knock/";
const PUSHKEY: &str = "knock-fallback";
const FIRST: &str = "127.0.0.1";
const LAST: &str = "127.0.0.2";

/// Has a resident bound to [`LAST`] asked after every other.
///
/// The servers a request names are otherwise asked in random order, which would
/// let the good resident answer before the refused one is reached.
const LAST_ASKED: &str = r#"rooms.joins.deprioritize_servers=["^127\\.0\\.0\\.2$"]"#;

/// A resident server that accepts knocks.
///
/// It answers a make_knock with its template and a send_knock with an empty
/// room summary, and notes whether either reached it.
struct Resident {
	name: OwnedServerName,
	template: Value,
	make_knock: AtomicBool,
	send_knock: AtomicBool,
}

/// Records, when a watched row is first written, whether the knocking user's
/// knock row records a count at which the room holds an event.
///
/// A row written ahead of the knock's event finds no knock row, or one whose
/// count no event of the room's holds.
struct KnockedAtRow {
	counts: Arc<Map>,
	events: Arc<Map>,
	count_key: Vec<u8>,
	shortroomid: u64,
	found: OnceLock<bool>,
}

/// A knock this server refuses to build, which a resident then accepts, writes
/// neither its knock row nor its badge ahead of the knock's event.
///
/// The room's invite rule refuses the local knock, so it goes through a
/// resident and is appended here. The first resident asked answers with a
/// template for a join, so the knock passes it by for the next. A watcher on
/// each of the two rows, when it first wakes, finds a timeline row at the knock
/// row's count. The user keeps the room's own summary.
#[test]
fn a_fallback_knock_writes_nothing_ahead_of_its_event() -> Result {
	let options = stub::OPTIONS.into_iter().chain([LAST_ASKED]);

	boot("knock-fallback", options, exercise)
}

async fn exercise(services: &Services, base: &str) -> Result {
	register(services, "alice", OWNER_TOKEN).await?;

	let bob = register(services, "bob", KNOCKER_TOKEN).await?;
	let owner = Client { services, base, token: OWNER_TOKEN };
	let knocker = Client { services, base, token: KNOCKER_TOKEN };
	let room_id = owner.create_private_room().await?;

	let (refused, _refused_stub) = resident(services, &room_id, &bob, FIRST, "join").await?;
	let (accepting, _stub) = resident(services, &room_id, &bob, LAST, "knock").await?;

	set_pusher(services, &bob).await?;

	let knocked = probe(services, &room_id, &bob).await?;
	let badged = probe(services, &room_id, &bob).await?;
	let knock_row = serialize_key((&bob, &room_id))?;
	let badge_row = [b"$", bob.as_bytes(), &[0xFF], PUSHKEY.as_bytes(), &[0xFF]].concat();
	let knock_watcher =
		pin!(services.db["userroomid_knockedstate"].watch_raw_prefix_once(knock_row));

	let badge_watcher =
		pin!(services.db["servernameevent_data"].watch_raw_prefix_once(badge_row));

	arm(knock_watcher, &knocked);
	arm(badge_watcher, &badged);

	let path = format!("knock/{room_id}?via={}&via={}", accepting.name, refused.name);

	knocker.post(&path, &json!({})).await?;

	assert!(
		refused.make_knock.load(Ordering::Relaxed),
		"the refused resident was asked first"
	);

	assert!(!refused.send_knock.load(Ordering::Relaxed), "and was sent no knock");

	assert!(
		accepting.make_knock.load(Ordering::Relaxed),
		"the knock reached the next resident"
	);

	assert!(accepting.send_knock.load(Ordering::Relaxed), "which accepted it");
	assert_eq!(knocked.found.get(), Some(&true), "no knock row ahead of the event");
	assert_eq!(badged.found.get(), Some(&true), "nor the badge");

	let summary = services
		.state_cache
		.knock_state(&bob, &room_id)
		.await?;

	let kinds: Vec<String> = summary
		.iter()
		.filter_map(|event| event.get_field("type").ok().flatten())
		.collect();

	assert!(
		kinds.iter().any(|kind| kind == "m.room.create"),
		"the room's own summary: {kinds:?}"
	);

	refused_before_a_failure(services, &knocker).await
}

/// A resident's refusal reaches the client, though a later server fails.
///
/// The configuration has the failing one asked last, whatever order the request
/// names them in.
async fn refused_before_a_failure(services: &Services, knocker: &Client<'_>) -> Result {
	let refusing = TcpListener::bind((FIRST, 0))?;
	let failing = TcpListener::bind((LAST, 0))?;
	let servers = [server_name(&refusing)?, server_name(&failing)?];
	let answers = |status: StatusCode, errcode: &'static str| {
		Router::new().fallback(move || {
			ready((status, Json(json!({ "errcode": errcode, "error": "stand-in" }))))
		})
	};

	let forbidden = answers(StatusCode::FORBIDDEN, "M_FORBIDDEN");
	let missing = answers(StatusCode::NOT_FOUND, "M_NOT_FOUND");
	let _refusing = serve(services, refusing, forbidden).await?;
	let _failing = serve(services, failing, missing).await?;
	let [first, last] = &servers;
	let url = knocker.url(&format!("knock/!elsewhere:example.org?via={last}&via={first}"));
	let reply = knocker.post_url(&url, &json!({})).await?;
	let status = reply.status().as_u16();
	let reply: Value = reply.json().await?;

	assert_eq!(status, 403, "{reply}");
	assert_eq!(reply["errcode"], "M_FORBIDDEN", "{reply}");

	Ok(())
}

/// Starts a resident of `room_id` on a loopback address, its template following
/// the room's current leaves.
///
/// The template is the user's own member event with the given membership, so
/// only `knock` makes it one for a knock.
async fn resident(
	services: &Services,
	room_id: &RoomId,
	user_id: &UserId,
	address: &str,
	membership: &str,
) -> Result<(Arc<Resident>, Stub)> {
	let listener = TcpListener::bind((address, 0))?;
	let name = server_name(&listener)?;
	let leaves: Vec<OwnedEventId> = services
		.state
		.get_forward_extremities(room_id)
		.map(ToOwned::to_owned)
		.collect()
		.await;

	let create = services
		.state_accessor
		.room_state_get_id(room_id, &StateEventType::RoomCreate, "")
		.await?;

	let template = json!({
		"room_version": services.server.config.rooms.default_version,
		"event": {
			"type": "m.room.member",
			"room_id": room_id,
			"sender": user_id,
			"state_key": user_id,
			"content": { "membership": membership },
			"prev_events": leaves,
			"auth_events": [create],
			"depth": 100,
		},
	});

	let resident = Arc::new(Resident {
		name,
		template,
		make_knock: AtomicBool::default(),
		send_knock: AtomicBool::default(),
	});

	let app = Router::new()
		.fallback(answer)
		.with_state(resident.clone());

	let stub = serve(services, listener, app).await?;

	Ok((resident, stub))
}

async fn answer(State(resident): State<Arc<Resident>>, uri: Uri) -> Response {
	let path = uri.path();
	let make_knock = path.contains(MAKE_KNOCK);

	resident
		.make_knock
		.fetch_or(make_knock, Ordering::Relaxed);

	resident
		.send_knock
		.fetch_or(path.contains(SEND_KNOCK), Ordering::Relaxed);

	if make_knock {
		return Json(&resident.template).into_response();
	}

	Json(json!({ "knock_room_state": [] })).into_response()
}

/// Gives the user an HTTP pusher, so the knock's write owes it a badge.
///
/// Its gateway refuses connections; only the queued row matters here.
async fn set_pusher(services: &Services, user_id: &UserId) -> Result {
	let data = HttpPusherData::new("http://127.0.0.1:9/_matrix/push/v1/notify".to_owned());
	let pusher: Pusher = PusherInit {
		ids: PusherIds::new(PUSHKEY.to_owned(), "org.example.app".to_owned()),
		kind: PusherKind::Http(data),
		app_display_name: "Tuwunel Test".into(),
		device_display_name: "Test Device".into(),
		profile_tag: None,
		lang: "en".into(),
	}
	.into();

	let action: PusherAction = SetPusherRequest::post(pusher).action;

	services
		.pusher
		.set_pusher(user_id, device_id!("KNOCKFALLBACK"), &action)
		.await?;

	Ok(())
}

async fn probe(
	services: &Services,
	room_id: &RoomId,
	user_id: &UserId,
) -> Result<Arc<KnockedAtRow>> {
	let shortroomid = services.short.get_shortroomid(room_id).await?;

	Ok(Arc::new(KnockedAtRow {
		counts: services.db["roomuserid_knockedcount"].clone(),
		events: services.db["pduid_pdu"].clone(),
		count_key: serialize_key((room_id, user_id))?.to_vec(),
		shortroomid,
		found: OnceLock::new(),
	}))
}

/// Polls the watcher once with the probe as its waker, which must find it
/// pending, outside tokio's cooperative budget.
///
/// With the budget spent, the watcher would return pending without registering,
/// and the runtime would wake the probe at its next yield.
fn arm<Watch>(watcher: Pin<&mut Watch>, probe: &Arc<KnockedAtRow>)
where
	Watch: Future,
{
	let waker = Waker::from(probe.clone());
	let polled = pin!(unconstrained(watcher)).poll(&mut Context::from_waker(&waker));

	assert!(polled.is_pending(), "the watcher is armed");
}

impl Wake for KnockedAtRow {
	fn wake(self: Arc<Self>) { self.wake_by_ref(); }

	fn wake_by_ref(self: &Arc<Self>) {
		let event_exists_at = |count: Handle<'_>| {
			let count = PduCount::Normal(u64_from_bytes(&count).unwrap_or_default());
			let pdu_id: RawPduId = PduId { shortroomid: self.shortroomid, count }.into();

			self.events
				.exists_blocking(pdu_id.as_bytes())
				.is_ok()
		};

		let found = self
			.counts
			.get_blocking(&self.count_key)
			.is_ok_and(event_exists_at);

		self.found.set(found).ok();
	}
}
