mod account_data;
mod at_write;
mod config;
mod crash;
mod exchange;
mod faults;
mod federation;
mod held;
mod manifold_room;
mod park;
mod pusher;
mod reopen;
mod room_state;
mod watch;

use std::{
	any::Any,
	env::{current_exe, temp_dir, var, var_os},
	fs::remove_dir_all,
	iter::{empty, once},
	panic::AssertUnwindSafe,
	path::{Path, PathBuf},
	pin::{Pin, pin},
	process::{Command as StdCommand, ExitStatus},
	slice::from_ref,
	sync::{
		Arc, Mutex,
		atomic::{AtomicUsize, Ordering},
	},
	task::{Context, Poll, Wake, Waker},
	thread::current as current_thread,
};

use futures::{FutureExt, StreamExt, TryStreamExt, future::ready};
use ruma::{
	CanonicalJsonObject, DeviceId, EventId, MilliSecondsSinceUnixEpoch, OwnedEventId, RoomId,
	RoomVersionId, ServerName, UserId,
	api::appservice::{Namespace, Namespaces, Registration, RegistrationInit},
	event_id,
	events::{
		AnyStrippedStateEvent, StateEventType, TimelineEventType,
		room::{
			create::RoomCreateEventContent,
			join_rules::{JoinRule, RoomJoinRulesEventContent},
			member::{MembershipState, RoomMemberEventContent},
		},
	},
	serde::{Base64, Raw},
	server_name,
	signatures::{Ed25519KeyPair, hash_and_sign_event},
	user_id,
};
use serde::Serialize;
use serde_json::{Value as JsonValue, from_value, json, to_value, to_vec};
use tokio::{process::Command, runtime::Handle, task::coop::unconstrained};
use tracing::{
	Level,
	dispatcher::DefaultGuard,
	subscriber::{NoSubscriber, set_default},
};
use tracing_subscriber::{layer::SubscriberExt, registry};
use tuwunel_core::{
	Err, Result, Server,
	arrayvec::ArrayVec,
	at,
	config::{Config, Figment, Sources},
	err, implement,
	log::{
		LogLevelReloadHandles, Logging,
		capture::{Capture, Data, Guard, Layer, State, Value},
	},
	metrics::Metrics,
	utils::{
		BoolExt, IterStream, calculate_hash, random_string, stream::TryReadyExt,
		sys::command_without_env_prefixes,
	},
};
use tuwunel_matrix::{
	Event, EventTypeExt, PduCount, PduId, RawPduId, TypeStateKey, event::gen_event_id,
	pdu::PduBuilder, room::state::resolution::StateMap,
	room_version::rules as room_version_rules,
};

pub(crate) use self::{
	account_data::{
		RETIRED_RULE, direct, disabled_room_rules, put_direct, put_disabled_room_rules,
		put_display_name_rule, put_member_count_rule, put_power_rule, put_predecessor_data,
		put_retired_mention_rules, successor, tags_event, write_holding,
	},
	at_write::{Append, sampled_at_write},
	config::{amend, without_admin_room},
	crash::{Crash, crash_at_write, view},
	exchange::{exchange, listen},
	faults::{Damage, Fault, damage, failed_read, refused},
	federation::{
		Followed, alice_join, asked, followed_room, loopback, member_event, public_room,
		public_room_created, receive, timeline_event, timeline_room, timeline_room_of,
		v12_create,
	},
	held::{Moves, Oldest, held_through_write},
	manifold_room::{manifold_cells, manifold_fixture, manifold_room, manifold_state},
	park::Park,
	pusher::{badges, http_pusher, put_pusher, queue_prefix},
	reopen::{open_server, readonly_server},
	room_state::{
		assert_appservice_state, damage_state, full_state, handle_map, manifold_rows, missed,
		missed_once, save_event_state, save_room_state, state_row_counts, state_with,
		store_unplaced_state, versions,
	},
	watch::{
		Expected as ExpectedRow, Row as WatchedRow, aggregate_count, event_state,
		expected_at_write, joined_position, one_write, readable, state_pointer,
	},
};
use crate::{
	Service as _, Services,
	appservice::RegistrationInfo,
	rooms::{
		manifold::current_rows, short::ShortStateHash, state::Events,
		state_cache::MembershipUpdate, timeline::RoomMutexGuard,
	},
	users,
	users::NewDevice,
};

pub(crate) struct Fixture {
	pub services: Arc<Services>,
}

struct DatabasePath(PathBuf);

type KeyDocument = ArrayVec<u8, 48>;

type Fields = Vec<Value>;

type Recorded = Arc<Mutex<Vec<(Level, Fields)>>>;

/// Records the fields of every warning the calling thread emits.
///
/// Recording lasts while the value lives; events at other levels, ERROR
/// included, are not recorded.
pub(crate) struct Warnings(Logs);

/// Records the level and fields of every event the calling thread emits at the
/// levels it was started with.
///
/// Recording lasts while the value lives.
pub(crate) struct Logs {
	recorded: Recorded,
	_capture: Guard,
	_subscriber: DefaultGuard,
}

/// Counts how often a task polled with it was woken.
///
/// `Waker::from` takes it behind an `Arc`.
#[derive(Default)]
pub(crate) struct Wakes(AtomicUsize);

/// Describes one v11 state event for `state_event` to sign.
///
/// The event is sent by `@bob:localhost` and signed with this server's key.
pub(crate) struct StateEvent<'a> {
	pub(crate) kind: &'a str,
	pub(crate) state_key: &'a str,
	pub(crate) content: &'a JsonValue,
	pub(crate) auth_events: &'a [&'a OwnedEventId],
}

/// A redaction for [`redact`] to send.
///
/// `target` goes in the event's top-level `redacts`; `content` is sent as it
/// is, so a test chooses whether it names the target too and what else it
/// holds.
pub(crate) struct Redaction<'a> {
	pub(crate) room: &'a RoomId,
	pub(crate) sender: &'a UserId,
	pub(crate) target: &'a EventId,
	pub(crate) content: JsonValue,
}

// Appending the 32-byte seed completes the RFC 8410 Ed25519 key document.
const ED25519_PKCS8_HEAD: [u8; 16] = [
	0x30, 0x2E, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2B, 0x65, 0x70, 0x04, 0x22, 0x04,
	0x20,
];

/// A bcrypt hash of `temp123` as Synapse writes one, at cost 4.
///
/// Made by Python bcrypt 3.2 running Synapse's `_do_hash`, as the fixtures in
/// `tuwunel_core::utils::hash::bcrypt` are.
pub(crate) const SYNAPSE_TEMP123: &str =
	"$2b$04$i5HtYTXiQ1Z84wjDcUZ8desol8lW.3WfqH6/m7wM5wkGR1ABftZAy";

const CHILD_TEST_ENV: &str = "SERVICE_TEST_CHILD";
const CHILD_DATABASE_ENV: &str = "SERVICE_TEST_DATABASE";
const CHILD_PHASE_ENV: &str = "SERVICE_TEST_PHASE";

/// Runs the calling test as [`fixture`] does, with the appservice registry's
/// boot-time load finished.
///
/// The parent process gets `None`, as from [`fixture`]; the child's registry is
/// ready by the time the test sees its services.
pub(crate) async fn loaded_fixture(config: Figment) -> Result<Option<Fixture>> {
	let Some(fixture) = fixture(config).await? else {
		return Ok(None);
	};

	fixture
		.services
		.appservice
		.clone()
		.worker()
		.await?;

	Ok(Some(fixture))
}

/// Runs the calling test in a child process and builds its services there.
///
/// The parent returns `None` after checking the child's result. Service references
/// form cycles, so only process exit releases their database handles.
pub(crate) async fn fixture(config: Figment) -> Result<Option<Fixture>> {
	phased_fixture(1, |_| config)
		.await
		.map(|phase| phase.map(at!(1)))
}

/// Runs the calling test once per phase, each in its own child process, on one
/// database.
///
/// Phases run in order, so a later phase can reopen what an earlier one wrote,
/// read-only for instance; a phase that writes for a later one syncs the WAL
/// first, since the child exits without closing the database. Each child
/// builds its services from the configuration `config` gives its phase, and
/// learns its index.
pub(crate) async fn phased_fixture<Config>(
	phases: usize,
	config: Config,
) -> Result<Option<(usize, Fixture)>>
where
	Config: FnOnce(usize) -> Figment,
{
	let thread = current_thread();
	let name = thread
		.name()
		.ok_or_else(|| err!("service fixture requires a named test thread"))?;

	match (var_os(CHILD_TEST_ENV), var_os(CHILD_DATABASE_ENV), var(CHILD_PHASE_ENV)) {
		| (None, None, _) => {
			run_test(name, phases).await?;
			Ok(None)
		},
		| (Some(child), Some(path), Ok(phase)) if child == name => {
			let phase: usize = phase.parse()?;

			if phase >= phases {
				return Err!("service fixture has no phase {phase}");
			}

			let fixture = build(config(phase), Path::new(&path)).await?;

			Ok(Some((phase, fixture)))
		},
		| _ => Err!("service fixture child markers do not match {name}"),
	}
}

async fn run_test(name: &str, phases: usize) -> Result {
	let path = temp_dir().join("tuwunel").join(random_string(32));
	let failed = (0..phases)
		.try_stream()
		.try_filter_map(async |phase| {
			let status = run_phase(name, &path, phase).await?;
			let failed = status
				.success()
				.is_false()
				.then_some((phase, status));

			Ok(failed)
		});

	let failed = pin!(failed).try_next().await?;

	// Arm cleanup only after reaping; cancellation must not remove an open database.
	let path = DatabasePath(path);

	if let Some((phase, status)) = failed {
		return Err!("isolated service test {name} phase {phase} failed with {status}");
	}

	if !path.0.is_dir() {
		return Err!("isolated service test {name} did not create its fixture");
	}

	Ok(())
}

async fn run_phase(name: &str, path: &Path, phase: usize) -> Result<ExitStatus> {
	let command = StdCommand::new(current_exe()?);
	let command = command_without_env_prefixes(command, &["CONDUIT_", "CONDUWUIT_", "TUWUNEL_"]);
	let status = Command::from(command)
		.arg(concat!("-", "-exact"))
		.arg(name)
		.env(CHILD_TEST_ENV, name)
		.env(CHILD_DATABASE_ENV, path)
		.env(CHILD_PHASE_ENV, phase.to_string())
		.kill_on_drop(true)
		.status()
		.await?;

	Ok(status)
}

async fn build(config: Figment, path: &Path) -> Result<Fixture> {
	let raw = Figment::new()
		.merge(("server_name", "localhost"))
		.merge(config)
		.merge(("database_path", path.to_string_lossy().as_ref()));

	let config = Config::new(&raw)?;
	let runtime = Handle::current();
	let logging = Logging {
		subscriber: Arc::new(NoSubscriber::new()),
		reload: LogLevelReloadHandles::default(),
		capture: Arc::new(State::new()),
	};

	let metrics = Metrics::new(Some(&runtime));
	let server =
		Arc::new(Server::new(config, Sources::default(), Some(&runtime), logging, metrics));

	let services = Services::build(server).await?;

	Ok(Fixture { services })
}

/// Awaits a fallible future, giving its error or its panic as text.
///
/// A case binds the whole result and compares it in one assertion, so a panic
/// inside fails at that case's assertion with the panic's message.
pub(crate) async fn caught<T, Fallible>(fallible: Fallible) -> Result<T, String>
where
	Fallible: Future<Output = Result<T>>,
{
	AssertUnwindSafe(fallible)
		.catch_unwind()
		.map(|caught| {
			caught
				.map_err(|panic| panicked(&*panic))
				.and_then(text)
		})
		.await
}

fn panicked(panic: &(dyn Any + Send)) -> String {
	let message = panic
		.downcast_ref()
		.map(String::as_str)
		.or_else(|| panic.downcast_ref::<&str>().copied())
		.unwrap_or("no message");

	format!("panicked: {message}")
}

/// Gives a result its error as text.
///
/// The service error has no equality, so a case binds a fallible read's whole
/// result this way and compares it in one assertion.
pub(crate) fn text<T>(result: Result<T>) -> Result<T, String> {
	result.map_err(|error| error.to_string())
}

/// Reports whether a result [`caught`] gave is an error whose text holds `part`.
///
/// [`caught`] gives a panic as text too, so a panic whose message holds `part`
/// also counts.
pub(crate) fn refuses<T>(result: &Result<T, String>, part: &str) -> bool {
	result
		.as_ref()
		.is_err_and(|error| error.contains(part))
}

pub(crate) fn owned_id<E: Event>(pdu: &E) -> OwnedEventId { pdu.event_id().to_owned() }

pub(crate) fn pdu_id(count: u64) -> RawPduId {
	PduId {
		shortroomid: 1,
		count: PduCount::Normal(count),
	}
	.into()
}

/// Makes one member event, stored as an outlier, the whole of a room's current
/// state.
///
/// The state cache is left as it was.
pub(crate) async fn save_member_state(
	services: &Services,
	room_id: &RoomId,
	user_id: &UserId,
	membership: &str,
) -> Result {
	let event_id = event_id!("$member:localhost");
	let content = json!({ "membership": membership });
	let cell = (&StateEventType::RoomMember, user_id.as_str());
	let entry = store_state_event(services, room_id, event_id, user_id, cell, &content).await?;

	save_room_state(services, room_id, &[entry].into()).await?;

	Ok(())
}

/// Builds a minimal PDU as JSON for seeding storage.
///
/// The event carries a placeholder hash and no signatures or references, so it
/// deserializes as a PDU without passing authorization.
pub(crate) fn pdu_json<Kind>(
	event_id: &EventId,
	room_id: &RoomId,
	sender: &UserId,
	kind: &Kind,
	content: &JsonValue,
) -> JsonValue
where
	Kind: Serialize + ?Sized,
{
	json!({
		"event_id": event_id, "room_id": room_id, "sender": sender, "type": kind,
		"content": content, "origin": "localhost", "origin_server_ts": 1, "depth": 1,
		"prev_events": [], "auth_events": [], "signatures": {},
		"hashes": {"sha256": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"},
	})
}

/// Builds an object nesting `levels` containers, counting itself.
///
/// The least it builds is an empty object, one container, for zero as for one.
pub(crate) fn nested(levels: usize) -> JsonValue {
	let wrapped = 1..levels;

	wrapped.fold(json!({}), |inner, _| once(("n", inner)).collect())
}

/// Sets the state key of an event built by [`pdu_json`].
///
/// Panics if the event is neither a JSON object nor null.
pub(crate) fn with_state_key(pdu: JsonValue, state_key: &str) -> JsonValue {
	with_field(pdu, "state_key", json!(state_key))
}

/// Sets one top-level field of a JSON event.
///
/// A signed event keeps its hashes and signatures, so it no longer verifies
/// unless redaction strips the field. Panics if the event is neither a JSON
/// object nor null.
pub(crate) fn with_field(mut pdu: JsonValue, key: &str, value: JsonValue) -> JsonValue {
	pdu[key] = value;
	pdu
}

/// Builds a v11 state event signed by this server.
///
/// The event carries a real content hash and signature, so it verifies with
/// this server's active key. It is returned in its wire form with its derived
/// ID.
pub(crate) fn signed_state(
	services: &Services,
	room_id: &RoomId,
	kind: &str,
	state_key: &str,
	content: &JsonValue,
) -> Result<(OwnedEventId, JsonValue)> {
	let version = RoomVersionId::V11;
	let sender = format!("@bob:{}", services.globals.server_name());
	let event = json!({
		"room_id": room_id, "sender": sender, "type": kind, "state_key": state_key,
		"content": content, "origin_server_ts": 1, "depth": 1, "prev_events": [],
		"auth_events": [],
	});

	signed(services, &version, event)
}

/// Signs an event with this server's key and derives its ID, both under the
/// given room version.
///
/// The event comes back in its wire form beside the derived ID.
pub(crate) fn signed(
	services: &Services,
	version: &RoomVersionId,
	event: JsonValue,
) -> Result<(OwnedEventId, JsonValue)> {
	let event = sign_event(services, version, from_value(event)?)?;
	let event_id = gen_event_id(&event, version)?;

	Ok((event_id, to_value(event)?))
}

fn sign_event(
	services: &Services,
	version: &RoomVersionId,
	mut event: CanonicalJsonObject,
) -> Result<CanonicalJsonObject> {
	services
		.server_keys
		.hash_and_sign_event(&mut event, version)?;

	Ok(event)
}

/// Builds the create event of a v11 room and the join of its creator,
/// `@bob:localhost`.
///
/// The create event comes first and the join second, each beside its event ID.
pub(crate) fn room(
	services: &Services,
	room_id: &RoomId,
) -> Result<[(OwnedEventId, JsonValue); 2]> {
	room_created(services, room_id, &json!({ "room_version": "11" }))
}

/// Builds a room as [`room`] does, from the given create content.
///
/// `content` is the create event's entire content, `room_version` included.
pub(crate) fn room_created(
	services: &Services,
	room_id: &RoomId,
	content: &JsonValue,
) -> Result<[(OwnedEventId, JsonValue); 2]> {
	let create = create_event(services, room_id, content)?;
	let join = state_event(services, room_id, StateEvent {
		kind: "m.room.member",
		state_key: "@bob:localhost",
		content: &json!({ "membership": "join" }),
		auth_events: &[&create.0],
	})?;

	Ok([create, join])
}

/// Builds a second create event for a room built by [`room`].
///
/// It sets `m.federate`, which the first leaves out, so the two differ.
pub(crate) fn other_create(
	services: &Services,
	room_id: &RoomId,
) -> Result<(OwnedEventId, JsonValue)> {
	create_event(services, room_id, &json!({ "room_version": "11", "m.federate": false }))
}

fn create_event(
	services: &Services,
	room_id: &RoomId,
	content: &JsonValue,
) -> Result<(OwnedEventId, JsonValue)> {
	state_event(services, room_id, StateEvent {
		kind: "m.room.create",
		state_key: "",
		content,
		auth_events: &[],
	})
}

/// Builds a v11 create event for a remote room with `sender` as its creator.
///
/// The event is returned unsigned.
pub(crate) fn remote_create(room_id: &RoomId, sender: &UserId) -> JsonValue {
	json!({
		"type": "m.room.create",
		"state_key": "",
		"content": { "room_version": "11" },
		"room_id": room_id,
		"sender": sender,
		"origin_server_ts": 1,
		"depth": 1,
		"prev_events": [],
		"auth_events": [],
	})
}

/// Builds a join for a room's creator sent by `@mallory:remote.example`,
/// following only the room's create event.
///
/// The room version's rules allow that shape before they check that a join is
/// self-sent. The event is returned unsigned.
pub(crate) fn creator_join(
	room_id: &RoomId,
	creator: &str,
	create_id: &OwnedEventId,
) -> JsonValue {
	json!({
		"type": "m.room.member",
		"state_key": creator,
		"content": { "membership": "join" },
		"room_id": room_id,
		"sender": "@mallory:remote.example",
		"origin_server_ts": 1,
		"depth": 2,
		"prev_events": [create_id],
		"auth_events": [create_id],
	})
}

/// Signs a v11 state event of `@bob:localhost` with this server's key, as
/// another server would relay it.
///
/// Its previous event is the last of its auth events.
pub(crate) fn state_event(
	services: &Services,
	room_id: &RoomId,
	event: StateEvent<'_>,
) -> Result<(OwnedEventId, JsonValue)> {
	let prev_events = event
		.auth_events
		.last()
		.map(from_ref)
		.unwrap_or_default();

	signed_event(services, room_id, event, prev_events)
}

/// Signs a v11 state event of `@bob:localhost` naming the given previous
/// events.
///
/// Its depth is one more than the number of its auth events.
pub(crate) fn signed_event(
	services: &Services,
	room_id: &RoomId,
	StateEvent { kind, state_key, content, auth_events }: StateEvent<'_>,
	prev_events: &[&OwnedEventId],
) -> Result<(OwnedEventId, JsonValue)> {
	let event = json!({
		"type": kind,
		"state_key": state_key,
		"content": content,
		"room_id": room_id,
		"sender": "@bob:localhost",
		"origin_server_ts": 1,
		"depth": auth_events.len().saturating_add(1),
		"prev_events": prev_events,
		"auth_events": auth_events,
	});

	signed(services, &RoomVersionId::V11, event)
}

/// Derives a signing key for another server from its name and stores its
/// verify key, as fetching that server's keys would.
///
/// Events the server signs with the key then verify here without a fetch. The
/// same origin and event produce the same signature across test phases.
pub(crate) fn remote_key(services: &Services, origin: &ServerName) -> Result<Ed25519KeyPair> {
	let seed = calculate_hash(once(origin.as_bytes()));
	let document: KeyDocument = ED25519_PKCS8_HEAD
		.iter()
		.chain(&seed)
		.copied()
		.collect();

	let key = Ed25519KeyPair::from_der(&document, "remote".into())
		.map_err(|e| err!("{origin} key: {e}"))?;

	let key_id = format!("ed25519:{}", key.version());
	let public_key: Base64 = Base64::new(key.public_key().to_vec());
	let keys = json!({
		"server_name": origin,
		"valid_until_ts": MilliSecondsSinceUnixEpoch::now(),
		"verify_keys": { key_id: { "key": public_key } },
		"old_verify_keys": {},
		"signatures": {},
	});

	services.db["server_signingkeys"].insert(origin.as_bytes(), to_vec(&keys)?);

	Ok(key)
}

/// Generates a signing key under the given key version, storing nothing.
///
/// Events signed with it name the key `ed25519:` followed by that version. No
/// server is recorded as holding it.
pub(crate) fn key_pair(version: &str) -> Result<Ed25519KeyPair> {
	Ed25519KeyPair::from_der(&Ed25519KeyPair::generate(), version.into())
		.map_err(|e| err!("{version} key: {e}"))
}

/// Signs an event as another server and derives its ID, both under the given
/// room version.
///
/// The event comes back in its wire form beside the derived ID.
pub(crate) fn remote_signed(
	origin: &ServerName,
	key: &Ed25519KeyPair,
	version: &RoomVersionId,
	event: JsonValue,
) -> Result<(OwnedEventId, JsonValue)> {
	let event = remote_sign_event(origin, key, version, from_value(event)?)?;
	let event_id = gen_event_id(&event, version)?;

	Ok((event_id, to_value(event)?))
}

fn remote_sign_event(
	origin: &ServerName,
	key: &Ed25519KeyPair,
	version: &RoomVersionId,
	mut event: CanonicalJsonObject,
) -> Result<CanonicalJsonObject> {
	let rules = room_version_rules(version)?;

	hash_and_sign_event(origin.as_str(), key, &mut event, &rules.redaction)
		.map_err(|e| err!("sign event as {origin}: {e}"))?;

	Ok(event)
}

/// Decodes stripped state events as JSON values, for comparing what a client is
/// shown.
///
/// Fails on the first event that is not valid JSON.
pub(crate) fn json_events(state: &[Raw<AnyStrippedStateEvent>]) -> Result<Vec<JsonValue>> {
	state
		.iter()
		.map(|event| {
			event
				.deserialize_as_unchecked()
				.map_err(Into::into)
		})
		.collect()
}

/// Stores a signed event as an outlier under its ID, returning its state entry.
///
/// The ID goes into the stored JSON, where an auth-event read expects it and a
/// signed event of a recent room version has none.
pub(crate) async fn store_signed(
	services: &Services,
	event_type: &StateEventType,
	state_key: &str,
	event_id: &EventId,
	event: JsonValue,
) -> Result<(TypeStateKey, OwnedEventId)> {
	let event = with_field(event, "event_id", json!(event_id));

	store_outlier(services, event_type, state_key, event_id, event).await
}

/// Stores a JSON event as an outlier, returning its state entry.
///
/// The event need not parse as a PDU, as with the stripped state a knock
/// stored in an earlier release. `state_key` keys the entry, whatever state key
/// the event itself carries. The event gets its short ID here, so a later save of
/// a state that holds it draws no count for the event.
pub(crate) async fn store_outlier(
	services: &Services,
	event_type: &StateEventType,
	state_key: &str,
	event_id: &EventId,
	pdu: JsonValue,
) -> Result<(TypeStateKey, OwnedEventId)> {
	let pdu: CanonicalJsonObject = from_value(pdu)?;

	services.timeline.add_pdu_outlier(event_id, &pdu);
	services
		.short
		.get_or_create_shorteventid(event_id)
		.await?;

	Ok(state_cell(event_type, state_key, event_id))
}

/// Pairs a state cell's type and state key with the event that holds it.
///
/// Nothing is stored, and the event gets no short ID.
pub(crate) fn state_cell(
	event_type: &StateEventType,
	state_key: &str,
	event_id: &EventId,
) -> (TypeStateKey, OwnedEventId) {
	(event_type.with_state_key(state_key), event_id.to_owned())
}

/// Stores a state event of a room as an outlier, returning its state entry.
///
/// The event can be read by its ID even while no state of the room holds it.
pub(crate) async fn store_state_event(
	services: &Services,
	room_id: &RoomId,
	event_id: &EventId,
	sender: &UserId,
	(event_type, state_key): (&StateEventType, &str),
	content: &JsonValue,
) -> Result<(TypeStateKey, OwnedEventId)> {
	let pdu = pdu_json(event_id, room_id, sender, event_type, content);

	store_outlier(services, event_type, state_key, event_id, with_state_key(pdu, state_key)).await
}

/// Reads the member events a state adds to a room without state, as its replay
/// takes them.
///
/// Every cell of `state` counts as added, and the events come back sorted by the
/// member each names.
pub(crate) async fn added_events(
	services: &Services,
	state: &StateMap<OwnedEventId>,
) -> Result<Events> {
	let cells = services
		.short
		.get_or_create_short_state(state)
		.await?;

	services.state.replay_events(cells).await
}

/// Deletes an event's reverse mapping.
///
/// The forward one stays, so a state still names the event by its short ID, which
/// no longer resolves.
pub(crate) async fn unmap_event(services: &Services, event_id: &EventId) -> Result {
	let shorteventid = services.short.get_shorteventid(event_id).await?;

	services.db["shorteventid_eventid"].del(shorteventid);

	let resolved: Result<OwnedEventId> = services
		.short
		.get_eventid_from_short(shorteventid)
		.await;

	assert!(resolved.is_err(), "{event_id} still resolves");
	Ok(())
}

/// Creates a user with one device for each ID given.
///
/// Key and connection writes are skipped for a device that does not exist, so
/// tests of them start from devices created here. Tests pass a few IDs, so the
/// devices are created in turn.
pub(crate) async fn create_devices(
	users: &users::Service,
	user_id: &UserId,
	device_ids: &[&DeviceId],
) -> Result {
	users.create(user_id, None, None).await?;

	for &device_id in device_ids {
		let new_device = NewDevice {
			device_id: Some(device_id),
			..Default::default()
		};

		users.create_device(user_id, new_device).await?;
	}

	Ok(())
}

/// Creates a local account holding a password hash imported from Synapse.
///
/// The account is created with a placeholder password whose hash is then
/// overwritten in place, since no account API stores a hash it did not make.
pub(crate) async fn imported_user(services: &Services, user_id: &UserId, hash: &str) -> Result {
	services
		.users
		.create(user_id, Some("placeholder"), None)
		.await?;

	services.db["userid_password"].insert(user_id, hash);

	Ok(())
}

/// Points the room's current state at a snapshot, under the room's state lock.
///
/// The rows of the room's current state change in the same write, as a live one
/// leaves them: they hold the version the handle names, and nothing when it names
/// none. The guard drops with the write, so the caller holds no lock afterwards.
///
/// # Panics
///
/// When a read fails: of the handle's version, of the room's rows or of the
/// version's cells. A handle that names no version is no failure.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn set_room_state(
	services: &Services,
	room_id: &RoomId,
	shortstatehash: ShortStateHash,
) {
	let manifold = &services.manifold;
	let lock = services.state.mutex.lock(room_id).await;
	let txn = services
		.state
		.stage_room_state(services.db.txn(), room_id, shortstatehash, &lock);

	let (txn, _) = manifold
		.stage_current_clear(txn, room_id)
		.await
		.expect("the rows of the room's current state are read");

	let version = manifold
		.resolve(shortstatehash)
		.await
		.expect("the handle is resolved");

	let Some(version) = version else {
		txn.execute();
		return;
	};

	let named = manifold.stage_currents(txn, current_rows(room_id, shortstatehash, empty()));

	manifold
		.version_full(&version)
		.ready_try_fold(named, |txn, (cell, event)| {
			let rows = current_rows(room_id, shortstatehash, once((&cell, Some(event))));
			let cell_row = rows.skip(1); // the version row, staged above

			Ok(manifold.stage_currents(txn, cell_row))
		})
		.await
		.expect("the version's cells are read")
		.execute();
}

/// Returns a room's forward extremities, in key order.
pub(crate) async fn leaves(services: &Services, room_id: &RoomId) -> Vec<OwnedEventId> {
	services
		.state
		.get_forward_extremities(room_id)
		.map(ToOwned::to_owned)
		.collect()
		.await
}

/// Records `user`'s membership in `room` at a fresh count, rebuilding the
/// room's joined count and servers.
///
/// The count is held until the update finishes, so it cannot retire before the
/// membership it orders is written.
pub(crate) async fn set_membership(
	services: &Services,
	room_id: &RoomId,
	user_id: &UserId,
	membership: MembershipState,
) -> Result {
	let count = services.globals.next_count();
	let update = membership_update(room_id, user_id, membership, *count);

	services
		.state_cache
		.update_membership(update)
		.await?;

	drop(count);

	Ok(())
}

/// Builds a state-cache membership update with no event behind it.
///
/// It is the user's own transition to a bare membership, with the defaults of
/// `MembershipUpdate::self_sent`. A caller taking the count from `next_count`
/// must hold its permit until the update is awaited, so the row lands before
/// the count retires.
pub(crate) fn membership_update<'a>(
	room_id: &'a RoomId,
	user_id: &'a UserId,
	membership: MembershipState,
	count: u64,
) -> MembershipUpdate<'a> {
	let content = RoomMemberEventContent::new(membership);

	MembershipUpdate::self_sent(room_id, user_id, content, PduCount::Normal(count))
}

/// Builds this server's `bridge` appservice, whose users are the names
/// matching `@bridged_.*:localhost`.
///
/// The appservice is not registered.
pub(crate) fn bridge() -> Result<RegistrationInfo> {
	let namespaces = Namespaces {
		users: namespace("@bridged_.*:localhost"),
		..Namespaces::new()
	};

	let registration = appservice_registration("bridge", namespaces);

	RegistrationInfo::new(registration, server_name!("localhost"))
}

/// Tests whether the appservice registry accepts `token` as an `as_token`.
///
/// A failed lookup of any kind reads as not accepted.
pub(crate) async fn as_token_accepted(services: &Services, token: &str) -> bool {
	services
		.appservice
		.find_from_access_token(token)
		.await
		.is_ok()
}

/// Builds an appservice registration sending to a URL, its tokens and sender
/// named after `id`.
pub(crate) fn appservice_registration(id: &str, namespaces: Namespaces) -> Registration {
	RegistrationInit {
		id: id.to_owned(),
		url: Some(format!("http://{id}.test")),
		as_token: format!("{id}_as_token"),
		hs_token: format!("{id}_hs_token"),
		sender_localpart: format!("{id}_bot"),
		namespaces,
		rate_limited: None,
		protocols: None,
	}
	.into()
}

/// Returns one non-exclusive appservice namespace of the names `regex`
/// matches.
pub(crate) fn namespace(regex: &str) -> Vec<Namespace> {
	vec![Namespace::new(false, regex.to_owned())]
}

/// Creates alice's and bob's accounts.
///
/// It fails when either exists, so a test calls it once.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn accounts(services: &Services) -> Result {
	for user in [alice(), bob()] {
		services
			.users
			.create(user, Some("password"), None)
			.await?;
	}

	Ok(())
}

/// The local user `@alice:localhost`.
///
/// Naming the user creates no account.
pub(crate) fn alice() -> &'static UserId { user_id!("@alice:localhost") }

/// The local user `@bob:localhost`.
///
/// Naming the user creates no account.
pub(crate) fn bob() -> &'static UserId { user_id!("@bob:localhost") }

/// Creates a v11 invite-only room `creator` joined, with `member` invited.
///
/// It takes the room's state lock itself, for the four events it appends.
pub(crate) async fn invite(
	services: &Services,
	room: &RoomId,
	creator: &UserId,
	member: &UserId,
) -> Result {
	let state_lock = services.state.mutex.lock(room).await;

	invite_only(services, room, creator, &state_lock).await?;

	services
		.timeline
		.build_and_append_pdu(
			membership(member, MembershipState::Invite),
			creator,
			room,
			&state_lock,
		)
		.await?;

	Ok(())
}

/// Creates a v11 invite-only room `creator` joined.
///
/// The guard must belong to `room`.
pub(crate) async fn invite_only(
	services: &Services,
	room: &RoomId,
	creator: &UserId,
	state_lock: &RoomMutexGuard,
) -> Result {
	let create = RoomCreateEventContent {
		room_version: RoomVersionId::V11,
		..RoomCreateEventContent::new_v11()
	};

	created_room(services, room, creator, &create, JoinRule::Invite, state_lock).await
}

/// Creates a room of a version before 11 from its join rule, with `creator`
/// joined.
///
/// Its create event names the creator, as those versions require. The guard must
/// belong to `room`.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn legacy_room(
	services: &Services,
	room: &RoomId,
	version: &RoomVersionId,
	creator: &UserId,
	rule: JoinRule,
	state_lock: &RoomMutexGuard,
) -> Result {
	let create = RoomCreateEventContent {
		room_version: version.clone(),
		..RoomCreateEventContent::new_v1(creator.to_owned())
	};

	created_room(services, room, creator, &create, rule, state_lock).await
}

/// Creates a room from its create event's content and its join rule, with
/// `creator` joined.
///
/// The guard must belong to `room`.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn created_room(
	services: &Services,
	room: &RoomId,
	creator: &UserId,
	create: &RoomCreateEventContent,
	rule: JoinRule,
	state_lock: &RoomMutexGuard,
) -> Result {
	let _short_id = services
		.short
		.get_or_create_shortroomid(room)
		.await?;

	let events = [
		PduBuilder::state("", create),
		membership(creator, MembershipState::Join),
		PduBuilder::state("", &RoomJoinRulesEventContent::new(rule)),
	];

	services
		.timeline
		.build_and_append_pdus(events, creator, room, state_lock)
		.await
}

/// Appends `user_id`'s join to a room that lets them in, and returns its ID.
///
/// The guard must belong to `room`.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn join(
	services: &Services,
	room: &RoomId,
	user_id: &UserId,
	state_lock: &RoomMutexGuard,
) -> Result<OwnedEventId> {
	let join = membership(user_id, MembershipState::Join);

	services
		.timeline
		.build_and_append_pdu(join, user_id, room, state_lock)
		.await
}

/// Changes a member's display name in `room`, where any member may do so
/// whatever the room's power levels are.
///
/// It takes the room's state lock itself. Without a name, the member is left
/// with none.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn rename(
	services: &Services,
	room: &RoomId,
	user_id: &UserId,
	displayname: Option<&str>,
) -> Result {
	let state_lock = services.state.mutex.lock(room).await;

	services
		.timeline
		.build_and_append_pdu(renamed(user_id, displayname), user_id, room, &state_lock)
		.await
		.map(drop)
}

/// Builds the member event by which `user_id`, already joined, changes their
/// display name.
///
/// They stay joined. Without a name, the event leaves them with none.
pub(crate) fn renamed(user_id: &UserId, displayname: Option<&str>) -> PduBuilder {
	let content = RoomMemberEventContent {
		displayname: displayname.map(ToOwned::to_owned),
		..RoomMemberEventContent::new(MembershipState::Join)
	};

	PduBuilder::state(user_id.as_str(), &content)
}

/// Builds `user_id`'s member event with bare `membership` content.
///
/// The event's state key is `user_id`; the caller supplies its sender, who
/// differs for an invite or a kick.
pub(crate) fn membership(user_id: &UserId, membership: MembershipState) -> PduBuilder {
	PduBuilder::state(user_id.as_str(), &RoomMemberEventContent::new(membership))
}

/// Builds and appends an event of `@bob:localhost`'s, returning its ID.
///
/// It takes the room's state lock itself, so the caller must not hold it.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn append_built(
	services: &Services,
	room: &RoomId,
	builder: PduBuilder,
) -> Result<OwnedEventId> {
	let state_lock = services.state.mutex.lock(room).await;

	services
		.timeline
		.build_and_append_pdu(builder, bob(), room, &state_lock)
		.await
}

/// Sends an `m.room.message` with `content` as `sender`.
///
/// The guard must belong to `room`.
pub(crate) async fn send(
	services: &Services,
	room: &RoomId,
	sender: &UserId,
	content: JsonValue,
	state_lock: &RoomMutexGuard,
) -> Result<OwnedEventId> {
	let builder = PduBuilder {
		content: Raw::new(&from_value(content)?)?,
		..PduBuilder::default()
	};

	services
		.timeline
		.build_and_append_pdu(builder, sender, room, state_lock)
		.await
}

/// Maps `root` to a position in `room` that holds no event, and returns that
/// position.
///
/// A reply naming it as its thread's root is stored, then fails its thread
/// effect.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn damage_root(
	services: &Services,
	room: &RoomId,
	root: &EventId,
) -> Result<RawPduId> {
	let shortroomid = services.short.get_shortroomid(room).await?;
	let count = PduCount::Normal(u64::MAX >> 1);
	let root_id: RawPduId = PduId { shortroomid, count }.into();

	services.db["eventid_pduid"].insert(root.as_bytes(), root_id.as_bytes());

	Ok(root_id)
}

/// Sends a redaction and returns the redaction event's ID.
///
/// The guard must belong to the redaction's room.
pub(crate) async fn redact(
	services: &Services,
	Redaction { room, sender, target, content }: Redaction<'_>,
	state_lock: &RoomMutexGuard,
) -> Result<OwnedEventId> {
	let builder = PduBuilder {
		event_type: TimelineEventType::RoomRedaction,
		content: Raw::new(&from_value(content)?)?,
		redacts: Some(target.to_owned()),
		..PduBuilder::default()
	};

	services
		.timeline
		.build_and_append_pdu(builder, sender, room, state_lock)
		.await
}

/// Polls a pinned future once with `waker`, outside tokio's cooperative budget.
///
/// Watch tests poll a subscriber before and after a write to see whether the
/// write woke it. With the budget spent, a tokio resource would return
/// `Pending` without registering and have the runtime wake `waker` at its next
/// yield, which a probe would take for a notification. Wakes from any other
/// source, the future itself included, still reach `waker`.
pub(crate) fn poll_once<F: Future>(future: Pin<&mut F>, waker: &Waker) -> Poll<F::Output> {
	pin!(unconstrained(future)).poll(&mut Context::from_waker(waker))
}

impl Wakes {
	#[inline]
	pub(crate) fn count(&self) -> usize { self.0.load(Ordering::SeqCst) }
}

impl Wake for Wakes {
	fn wake(self: Arc<Self>) { self.wake_by_ref(); }

	fn wake_by_ref(self: &Arc<Self>) { self.0.fetch_add(1, Ordering::SeqCst); }
}

/// Asserts that a future waits while a guard is held, then releases the guard
/// and awaits the future.
///
/// Lock tests start a writer while holding the lock it needs, and expect it to
/// finish once the lock is free.
pub(crate) async fn released_by<Guard, F: Future>(guard: Guard, future: F) -> F::Output {
	released_after(guard, ready(()), future).await
}

/// Asserts that a future waits while a guard is held, runs `meanwhile` as the
/// guard's holder, then releases the guard and awaits the future.
///
/// Lock tests change or check the guarded state in `meanwhile`, so a writer
/// that read or wrote it before taking the lock is caught.
pub(crate) async fn released_after<Guard, M, F>(
	guard: Guard,
	meanwhile: M,
	future: F,
) -> F::Output
where
	M: Future<Output = ()>,
	F: Future,
{
	let future = pin!(future);
	let future = assert_pending(future);

	meanwhile.await;
	drop(guard);
	future.await
}

/// Asserts that a future waits on its first poll, and returns it to be awaited.
///
/// The first poll passes a waker that does nothing, so nothing wakes the
/// future: the caller awaits the returned future to drive it on.
pub(crate) fn assert_pending<F: Future>(mut future: Pin<&mut F>) -> Pin<&mut F> {
	assert!(
		poll_once(future.as_mut(), Waker::noop()).is_pending(),
		"must wait for the guard"
	);

	future
}

/// Starts recording warnings on the calling thread.
///
/// The capture layer replaces the calling thread's default subscriber until the
/// value is dropped.
#[implement(Warnings)]
pub(crate) fn capture() -> Self { Self(Logs::capture(&[Level::WARN])) }

#[implement(Warnings)]
#[inline]
pub(crate) fn count(&self) -> usize { self.0.recorded.lock().expect("locked").len() }

/// Reports whether any recorded warning carries the named field with the given
/// value.
///
/// The value is compared with the field's formatted text, and an event's
/// message is recorded under the `message` field name.
#[implement(Warnings)]
pub(crate) fn warned(&self, name: &str, value: &str) -> bool {
	self.0
		.recorded
		.lock()
		.expect("locked")
		.iter()
		.any(|(_, fields)| carries(fields, (name, value)))
}

/// Reports whether the text occurs anywhere in a recorded warning.
///
/// Unlike [`warned`](Warnings::warned) it searches within every field, the message
/// included, so a test can show that a secret was never logged.
#[implement(Warnings)]
pub(crate) fn contain(&self, text: &str) -> bool {
	self.0
		.recorded
		.lock()
		.expect("locked")
		.iter()
		.flat_map(|(_, fields)| fields)
		.any(|(_, value)| value.contains(text))
}

/// Starts recording the calling thread's events at the given levels.
///
/// The capture layer replaces the calling thread's default subscriber until the
/// value is dropped.
#[implement(Logs)]
pub(crate) fn capture(levels: &'static [Level]) -> Self {
	let logs = Arc::new(State::new());
	let recorded: Recorded = Arc::default();
	let sink = recorded.clone();
	let is_recorded = move |data: Data<'_>| levels.contains(&data.level());
	let capture = Capture::new(&logs, Some(is_recorded), move |data: Data<'_>| {
		sink.lock()
			.expect("locked")
			.push((data.level(), data.values.to_vec()));
	});

	Self {
		recorded,
		_capture: capture.start(),
		_subscriber: set_default(registry().with(Layer::new(&logs))),
	}
}

/// Counts the recorded events at `level` that carry every named field with its
/// given value.
///
/// Field values are matched against their formatted text. An empty field list
/// counts every event recorded at `level`.
#[implement(Logs)]
pub(crate) fn logged(&self, level: Level, fields: &[(&str, &str)]) -> usize {
	self.recorded
		.lock()
		.expect("locked")
		.iter()
		.filter(|(recorded, values)| {
			*recorded == level && fields.iter().all(|&field| carries(values, field))
		})
		.count()
}

fn carries(fields: &[Value], (name, value): (&str, &str)) -> bool {
	fields
		.iter()
		.any(|(field, text)| *field == name && text == value)
}

impl Drop for DatabasePath {
	fn drop(&mut self) { remove_dir_all(&self.0).ok(); }
}

mod tests {
	use std::{pin::pin, sync::Arc, task::Waker};

	use tokio::{
		sync::watch::channel,
		task::{consume_budget, coop::has_budget_remaining},
	};

	use super::{Wakes, poll_once};

	#[tokio::test]
	async fn poll_once_registers_a_watch_with_the_budget_spent() {
		let (sender, mut receiver) = channel(0);
		let wakes = Arc::new(Wakes::default());
		let waker = Waker::from(wakes.clone());
		let mut changed = pin!(receiver.changed()); // first poll reborrows through Pin::as_mut

		while has_budget_remaining() {
			consume_budget().await;
		}

		assert!(poll_once(changed.as_mut(), &waker).is_pending());
		assert!(!has_budget_remaining(), "the probe must leave the spent budget spent");

		sender.send_replace(1);
		assert_eq!(wakes.count(), 1, "the send must wake the probe");
		assert!(poll_once(changed, &waker).is_ready());
	}
}
