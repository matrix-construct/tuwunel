//! An appservice record queues its event for the appservices it concerns, as
//! the registry and the room's aliases are when it runs, and its membership in
//! the room state the record names.
//!
//! The tests here seed empty records, as those staged before records named their
//! state are, so each run reads the room's current membership.
//!
//! Once the registry has loaded, the run reads the interest of every
//! registration with a URL before it stages any queue row, so a failed read
//! queues nothing. It holds the registry through its commit's flush, so an
//! unregister falls wholly before the run or after it.

mod state;

use std::sync::atomic::Ordering;

use futures::{FutureExt, TryStreamExt, future::join};
use ruma::{
	RoomId, UserId,
	api::appservice::{Namespaces, Registration},
	event_id,
	events::room::member::MembershipState,
	room_alias_id, room_id, user_id,
};
use serde_json::{Value as JsonValue, json};
use tuwunel_core::{
	Error, Result,
	config::{AppServiceNamespace, Figment},
	itertools::Itertools,
	utils::{TryReadyExt, str_from_bytes},
};
use tuwunel_matrix::pdu::RawPduId;

use super::{
	super::{
		Effect,
		key::{Key, encode, lane, park, tag, unpark},
		parked::RETRIES,
		runner::{Held, Outcome},
	},
	Exit, idle, normal, parked, room_at, store_pdu, tick,
	worker::{
		crash_at, event_at, outstanding, outstanding_of, ran, reached_commit, reached_park,
		retired, with_worker,
	},
};
use crate::{
	Service as _, Services,
	sending::{Destination, SendingEvent},
	test_utils::{
		amend, appservice_registration, damage_root, fixture, invite, loaded_fixture, namespace,
		pdu_json, phased_fixture, released_after, send, set_membership, with_state_key,
	},
};

/// A short id no room the server creates in a test reaches.
const SHORT_ROOM_ID: u64 = 1 << 41;

#[tokio::test]
async fn a_record_queues_its_event_for_each_appservice_it_concerns() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let silent = Registration {
		url: None,
		..appservice_registration("silent", users("@.*:localhost"))
	};

	load(services, [
		appservice_registration("senders", users("@sent_.*:localhost")),
		appservice_registration("targets", users("@targeted_.*:localhost")),
		appservice_registration("members", users("@joined_.*:localhost")),
		appservice_registration("aliases", aliases("#aliased_.*:localhost")),
		appservice_registration("rooms", rooms("!matched:localhost")),
		appservice_registration("unmatched", users("@nobody_.*:localhost")),
		silent,
	])
	.await?;

	let someone = user_id!("@someone:localhost");
	let id = |offset: u64| normal(SHORT_ROOM_ID.saturating_add(offset), retired(services));
	let (sent, targeted, joined, aliased, matched) = (id(0), id(1), id(2), id(3), id(4));
	let target = user_id!("@targeted_b:localhost");
	let joined_room = room_id!("!joined:localhost");
	let aliased_room = room_id!("!aliased:localhost");

	seed_message(services, room_id!("!sent:localhost"), sent, user_id!("@sent_a:localhost"))?;
	seed_invite(services, room_id!("!targeted:localhost"), targeted, target)?;
	seed_message(services, joined_room, joined, someone)?;
	seed_message(services, aliased_room, aliased, someone)?;
	seed_message(services, room_id!("!matched:localhost"), matched, someone)?;

	let member = user_id!("@joined_c:localhost");

	set_membership(services, joined_room, member, MembershipState::Join).await?;
	services
		.alias
		.set_alias(room_alias_id!("#aliased_d:localhost"), aliased_room)
		.await?;

	for id in [sent, targeted, joined, aliased, matched] {
		assert_eq!(
			step(services, id).await,
			Outcome::Handled(record_key(id)),
			"each record runs"
		);
	}

	assert_eq!(queued(services, sent).await?, ["senders"], "the sender's namespace");
	assert_eq!(queued(services, targeted).await?, ["targets"], "the member target's");
	assert_eq!(queued(services, joined).await?, ["members"], "a joined user's");
	assert_eq!(queued(services, aliased).await?, ["aliases"], "a local alias's");
	assert_eq!(queued(services, matched).await?, ["rooms"], "the room's");
	assert_eq!(
		dispatched(services),
		[
			("aliases".to_owned(), aliased),
			("members".to_owned(), joined),
			("rooms".to_owned(), matched),
			("senders".to_owned(), sent),
			("targets".to_owned(), targeted),
		],
		"each row wakes its appservice's sender, none the silent registration's"
	);

	assert!(outstanding(services).await?.is_empty(), "every record is gone");

	Ok(())
}

#[tokio::test]
async fn a_reply_failing_after_its_commit_is_queued_for_its_appservice() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!sent:localhost");
	let creator = user_id!("@creator:localhost");
	let root = event_id!("$damaged:localhost");
	let thread = json!({"rel_type": "m.thread", "event_id": root});
	let reply = json!({"msgtype": "m.text", "body": "Bridged words", "m.relates_to": thread});

	load(services, [appservice_registration("senders", users("@creator:localhost"))]).await?;
	invite(services, room, creator, user_id!("@member:localhost")).await?;

	damage_root(services, room, root).await?;

	let state_lock = services.state.mutex.lock(room).await;

	send(services, room, creator, reply, &state_lock)
		.await
		.expect_err("the reply's thread root is unreadable");

	let stored = services.timeline.latest_pdu_in_room(room).await?;
	let id = services
		.timeline
		.get_pdu_id(&stored.event_id)
		.await?;

	let staged = outstanding_of(services, tag::APPSERVICE).await?;

	assert!(staged.contains(&id), "the reply's write staged its appservice record");
	assert!(dispatched(services).is_empty(), "and queued nothing itself");

	// The room's four creating events stage federation and appservice records,
	// and the reply a search record besides.
	with_worker(services, ran(services, 11)).await;

	assert_eq!(queued(services, id).await?, ["senders"], "the runner queues it");
	assert!(
		dispatched(services).contains(&("senders".to_owned(), id)),
		"and wakes its sender"
	);

	assert!(outstanding(services).await?.is_empty(), "and deletes every record");

	Ok(())
}

#[tokio::test]
async fn a_record_waits_for_the_registry_to_load() -> Result {
	let Some((phase, fixture)) = phased_fixture(2, |_| Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	if phase == 0 {
		let id = normal(SHORT_ROOM_ID, retired(services));

		seed_message(services, room_id!("!sent:localhost"), id, user_id!("@sent_a:localhost"))?;

		return services.db.engine.sync();
	}

	let records = outstanding(services).await?;

	assert_eq!(records.len(), 1, "the record outlives the restart");

	let id = records[0];

	services
		.appservice
		.load_appservice(appservice_registration("senders", users("@sent_.*:localhost")))
		.await?;

	assert_eq!(
		step(services, id).await,
		Outcome::Ended(record_key(id)),
		"its lane ends while the registry has not loaded"
	);

	let runs = with_worker(services, async {
		idle(&services.obligations.hooks.reads).await;

		assert!(queued(services, id).await?.is_empty(), "the worker's scan leaves it waiting");

		services.appservice.clone().worker().await?;

		Ok::<_, Error>(ran(services, 1).await)
	})
	.await?;

	assert_eq!(runs, [id], "the load runs it, with no hint");
	assert_eq!(queued(services, id).await?, ["senders"], "queueing the event");
	assert_eq!(dispatched(services), [("senders".to_owned(), id)], "and waking the sender");

	Ok(())
}

#[tokio::test]
async fn parked_records_waiting_on_a_failed_load_take_no_place_in_the_sweep() -> Result {
	let broken = json!({"id": "other", "as_token": "broken", "hs_token": "broken"});
	let Some(fixture) = fixture(Figment::new().merge(("appservice.broken", broken))).await?
	else {
		return Ok(());
	};

	let services = &fixture.services;

	services
		.appservice
		.clone()
		.worker()
		.await
		.expect_err("a registration whose id differs from its table's fails the load");

	let waiting: Vec<RawPduId> = (1..=RETRIES)
		.map(|shortroomid| park_record(services, shortroomid, tag::APPSERVICE))
		.try_collect()?;

	let probe = park_record(services, RETRIES.saturating_add(1), tag::PROBE)?;
	let runs = with_worker(services, async {
		tick(services).await;
		ran(services, 1).await
	})
	.await;

	assert_eq!(runs, [probe], "a tick runs the probe behind the waiting records");
	assert_eq!(
		parked(services).await?,
		waiting.iter().map(|&id| (id, 0, 1)).collect_vec(),
		"which wait still due, unchanged"
	);

	Ok(())
}

/// A reload that loads every registration releases what a failed startup load
/// held.
///
/// The waiting record runs then with no hint, and its event is queued for the
/// registration the reload corrected. A reload that is refused releases
/// nothing.
#[tokio::test]
async fn a_reload_after_a_failed_load_runs_the_waiting_records() -> Result {
	let broken = json!({
		"id": "other",
		"url": "http://senders.test",
		"as_token": "senders_as_token",
		"hs_token": "senders_hs_token",
		"users": [{"regex": "@sent_.*:localhost"}],
	});

	let config = Figment::new().merge(("appservice.senders", broken));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let appservice = &services.appservice;

	appservice
		.clone()
		.worker()
		.await
		.expect_err("a registration whose id differs from its table's fails the load");

	let id = normal(SHORT_ROOM_ID, retired(services));

	seed_message(services, room_id!("!sent:localhost"), id, user_id!("@sent_a:localhost"))?;

	let reloads = async {
		idle(&services.obligations.hooks.reads).await;

		appservice
			.reload()
			.await
			.expect_err("the registration is still broken");

		assert!(!appservice.ready(), "a refused reload completes nothing");
		assert!(queued(services, id).await?.is_empty(), "the record still waits");

		amend(services, |mut config| {
			config
				.appservice
				.get_mut("senders")
				.expect("inline appservice")
				.id = "senders".to_owned();

			config
		})?;

		appservice.reload().await?;

		let runs = ran(services, 1).await;

		Ok::<_, Error>(runs)
	};

	let runs = with_worker(services, reloads.boxed()).await?; // size firewall

	assert!(appservice.ready(), "the reload loaded every registration");
	assert_eq!(runs, [id], "which runs the record, with no hint");
	assert_eq!(queued(services, id).await?, ["senders"], "queueing its event");

	Ok(())
}

#[tokio::test]
async fn a_failed_read_of_one_appservices_interest_queues_the_event_for_none() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!sent:localhost");
	let id = normal(SHORT_ROOM_ID, retired(services));
	let key = record_key(id);

	load(services, [
		appservice_registration("senders", users("@sent_.*:localhost")),
		appservice_registration("aliases", aliases("#aliased_.*:localhost")),
	])
	.await?;

	seed_message(services, room, id, user_id!("@sent_a:localhost"))?;
	services
		.alias
		.set_alias(room_alias_id!("#aliased_d:localhost"), room)
		.await?;

	// An alias no read decodes, sorting before the room's real one.
	let unreadable = [room.as_bytes(), &[0xFF], &0_u64.to_be_bytes()].concat();

	services.db["aliasid_alias"].insert(&unreadable, b"\xFF\xFE");

	assert_eq!(step(services, id).await, Outcome::Handled(key.clone()), "the failed run parks");
	assert!(queued(services, id).await?.is_empty(), "queueing the event for neither");
	assert!(dispatched(services).is_empty(), "and waking no sender");
	assert!(outstanding(services).await?.is_empty(), "its record left the lane");

	let parked_records = &services.db["roomeffectpdu_parked"];
	let row = parked_records.get(&key).await?;

	assert!(unpark(&row).2.is_empty(), "keeping its empty value");

	services.db["aliasid_alias"].remove(&unreadable);
	parked_records.insert(&key, park(0, 1, &[]));
	services
		.obligations
		.try_run(Held::Parked, Effect::Appservice, &id, &key)
		.await?;

	assert_eq!(
		queued(services, id).await?,
		["aliases", "senders"],
		"its retry queues the event for both"
	);

	assert_eq!(dispatched(services).len(), 2, "waking both senders");
	assert!(parked_records.get(&key).await.is_err(), "and deletes the parked record");

	Ok(())
}

#[tokio::test]
async fn a_held_run_reads_the_registry_as_it_is_when_it_runs() -> Result {
	let Some(fixture) = loaded_fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let appservice = &services.appservice;
	let room = room_id!("!aliased:localhost");
	let id = normal(SHORT_ROOM_ID, retired(services));

	register(services, "gone", users("@someone_.*:localhost")).await?;
	register(services, "renamed", users("@nobody_.*:localhost")).await?;
	register(services, "aliases", aliases("#late_.*:localhost")).await?;

	seed_message(services, room, id, user_id!("@someone_a:localhost"))?;

	let park = services.obligations.hooks.park.lock().await;
	let changes = async {
		reached_park(services).await;
		appservice.unregister_appservice("gone").await?;
		register(services, "renamed", users("@someone_.*:localhost")).await?;

		services
			.alias
			.set_alias(room_alias_id!("#late_x:localhost"), room)
			.await?;

		drop(park);

		Ok::<_, Error>(())
	};

	let (outcome, changed) = join(step(services, id), changes).await;

	changed?;
	assert_eq!(outcome, Outcome::Handled(record_key(id)), "the held run commits");
	assert_eq!(
		queued(services, id).await?,
		["aliases", "renamed"],
		"for the registrations, aliases and namespaces it found"
	);

	Ok(())
}

#[tokio::test]
async fn a_reload_drops_participation_its_namespace_change_ends() -> Result {
	let Some(fixture) = loaded_fixture(inline("members", "@joined_.*:localhost")).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!joined:localhost");
	let someone = user_id!("@someone:localhost");
	let before = normal(SHORT_ROOM_ID, retired(services));

	seed_message(services, room, before, someone)?;
	set_membership(services, room, user_id!("@joined_c:localhost"), MembershipState::Join)
		.await?;

	assert_eq!(step(services, before).await, Outcome::Handled(record_key(before)));
	assert_eq!(queued(services, before).await?, ["members"], "a joined user's namespace");

	amend(services, |mut config| {
		let members = config
			.appservice
			.get_mut("members")
			.expect("inline appservice");

		members.users = vec![AppServiceNamespace {
			exclusive: false,
			regex: "@nobody_.*:localhost".to_owned(),
		}];

		config
	})?;

	services.appservice.reload().await?;

	let after = normal(SHORT_ROOM_ID, retired(services));

	seed_message(services, room, after, someone)?;

	assert_eq!(step(services, after).await, Outcome::Handled(record_key(after)));
	assert!(
		queued(services, after).await?.is_empty(),
		"the reloaded namespace matches no member"
	);

	Ok(())
}

fn inline(id: &str, regex: &str) -> Figment {
	let registration = json!({
		"url": format!("http://{id}.test"),
		"as_token": format!("{id}_as_token"),
		"hs_token": format!("{id}_hs_token"),
		"users": [{"regex": regex}],
	});

	Figment::new().merge((format!("appservice.{id}"), registration))
}

#[tokio::test]
async fn an_unregister_waits_for_a_run_past_its_interest() -> Result {
	let Some(fixture) = loaded_fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let appservice = &services.appservice;
	let id = normal(SHORT_ROOM_ID, retired(services));

	register(services, "gone", users("@sent_.*:localhost")).await?;

	seed_message(services, room_id!("!sent:localhost"), id, user_id!("@sent_a:localhost"))?;

	let commit = services.obligations.hooks.commit.lock().await;
	let unregister = async {
		reached_commit(services).await;

		assert!(queued(services, id).await?.is_empty(), "the held run has queued nothing");

		released_after(commit, async {}, appservice.unregister_appservice("gone")).await
	};

	let (outcome, unregistered) = join(step(services, id), unregister).await;

	unregistered?;
	assert_eq!(outcome, Outcome::Handled(record_key(id)), "the held run commits first");
	assert!(
		queued(services, id).await?.is_empty(),
		"and the unregister deletes the row it queued"
	);

	Ok(())
}

#[tokio::test]
async fn room_deletion_hands_off_its_appservice_records_first() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!sent:localhost");
	let id = normal(SHORT_ROOM_ID, retired(services));

	load(services, [appservice_registration("senders", users("@sent_.*:localhost"))]).await?;
	seed_message(services, room, id, user_id!("@sent_a:localhost"))?;
	services.obligations.delete_room(room).await?;

	assert_eq!(queued(services, id).await?, ["senders"], "the record reaches the queue first");
	assert_eq!(dispatched(services), [("senders".to_owned(), id)], "waking its sender");
	assert!(outstanding(services).await?.is_empty(), "no record is left outstanding");

	Ok(())
}

#[tokio::test]
async fn room_deletion_waits_for_a_held_run() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!sent:localhost");
	let id = normal(SHORT_ROOM_ID, retired(services));

	load(services, [appservice_registration("senders", users("@sent_.*:localhost"))]).await?;
	seed_message(services, room, id, user_id!("@sent_a:localhost"))?;

	let commit = services.obligations.hooks.commit.lock().await;
	let deletion = async {
		reached_commit(services).await;

		assert!(queued(services, id).await?.is_empty(), "the held run has queued nothing");
		assert!(dispatched(services).is_empty(), "nor woken a sender before its commit");

		released_after(commit, async {}, services.obligations.delete_room(room)).await
	};

	let (outcome, deleted) = join(step(services, id), deletion).await;

	deleted?;
	assert_eq!(outcome, Outcome::Handled(record_key(id)), "the held run commits");
	assert_eq!(queued(services, id).await?, ["senders"], "its row outlives the deletion");
	assert_eq!(
		dispatched(services),
		[("senders".to_owned(), id)],
		"woken once, the handoff finding the record gone"
	);

	assert!(outstanding(services).await?.is_empty(), "no record is left outstanding");
	assert!(parked(services).await?.is_empty(), "or parked");

	Ok(())
}

#[tokio::test]
async fn room_deletion_before_the_load_sweeps_appservice_records_unrun() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!sent:localhost");
	let id = normal(SHORT_ROOM_ID, retired(services));
	let registration = appservice_registration("senders", users("@sent_.*:localhost"));

	services
		.appservice
		.load_appservice(registration)
		.await?;

	seed_message(services, room, id, user_id!("@sent_a:localhost"))?;
	services.obligations.delete_room(room).await?;

	assert!(
		queued(services, id).await?.is_empty(),
		"a registry not yet loaded queues nothing"
	);
	assert!(dispatched(services).is_empty(), "and wakes no sender");
	assert!(outstanding(services).await?.is_empty(), "the record is swept");
	assert!(parked(services).await?.is_empty(), "as is the parked record its handoff left");
	assert_eq!(
		services
			.obligations
			.counters
			.parked
			.load(Ordering::Relaxed),
		1,
		"after its handoff parked it"
	);

	Ok(())
}

#[tokio::test]
async fn a_crash_before_the_run_leaves_the_handoff_to_the_restart() -> Result {
	let Some((phase, fixture)) = phased_fixture(2, |_| Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!sent:localhost");

	load(services, [appservice_registration("senders", users("@sent_.*:localhost"))]).await?;

	if phase == 0 {
		let id = normal(SHORT_ROOM_ID, retired(services));

		seed_message(services, room, id, user_id!("@sent_a:localhost"))?;

		return crash_at(services, Exit::Before).await;
	}

	let records = outstanding(services).await?;

	assert_eq!(records.len(), 1, "the record outlives a crash before its commit");
	assert!(queued(services, records[0]).await?.is_empty(), "with nothing queued");

	let runs = with_worker(services, ran(services, 1)).await;

	assert_eq!(runs, records, "the restart runs it");
	assert_eq!(queued(services, records[0]).await?, ["senders"], "and queues the event");

	Ok(())
}

#[tokio::test]
async fn the_event_is_durable_before_its_appservice_rows_are_visible() -> Result {
	let Some((phase, fixture)) = phased_fixture(2, |_| Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!sent:localhost");

	load(services, [appservice_registration("senders", users("@sent_.*:localhost"))]).await?;

	if phase == 0 {
		let _cork = services.db.cork();
		let id = normal(SHORT_ROOM_ID, retired(services));

		seed_message(services, room, id, user_id!("@sent_a:localhost"))?;

		return crash_at(services, Exit::Written).await;
	}

	let records = outstanding(services).await?;

	assert_eq!(records.len(), 1, "the record, written under a cork, survives the run's write");
	assert!(
		services
			.timeline
			.pdu_exists(&event_at(records[0]))
			.await,
		"as does its event"
	);

	assert!(
		queued(services, records[0]).await?.is_empty(),
		"though the rows written after the flush are lost"
	);

	let runs = with_worker(services, ran(services, 1)).await;

	assert_eq!(runs, records, "the restart runs it again");
	assert_eq!(queued(services, records[0]).await?, ["senders"], "and queues the event");

	Ok(())
}

/// Loads `registrations` into the registry.
///
/// The boot-time load then runs and succeeds, so the registry is ready and
/// appservice records can run.
async fn load<Registrations>(services: &Services, registrations: Registrations) -> Result
where
	Registrations: IntoIterator<Item = Registration>,
{
	for registration in registrations {
		services
			.appservice
			.load_appservice(registration)
			.await?;
	}

	services.appservice.clone().worker().await
}

async fn register(services: &Services, id: &str, namespaces: Namespaces) -> Result {
	services
		.appservice
		.register_appservice(appservice_registration(id, namespaces))
		.await
}

fn users(regex: &str) -> Namespaces {
	Namespaces {
		users: namespace(regex),
		..Namespaces::new()
	}
}

fn aliases(regex: &str) -> Namespaces {
	Namespaces {
		aliases: namespace(regex),
		..Namespaces::new()
	}
}

fn rooms(regex: &str) -> Namespaces {
	Namespaces {
		rooms: namespace(regex),
		..Namespaces::new()
	}
}

fn seed_message(services: &Services, room: &RoomId, id: RawPduId, sender: &UserId) -> Result {
	let content = json!({"msgtype": "m.text", "body": "bridged"});
	let pdu = pdu_json(&event_at(id), room, sender, "m.room.message", &content);

	store_with_record(services, room, id, &pdu)
}

fn seed_invite(services: &Services, room: &RoomId, id: RawPduId, target: &UserId) -> Result {
	let sender = user_id!("@admin:localhost");
	let content = json!({"membership": "invite"});
	let pdu = pdu_json(&event_at(id), room, sender, "m.room.member", &content);

	store_with_record(services, room, id, &with_state_key(pdu, target.as_str()))
}

fn store_with_record(
	services: &Services,
	room: &RoomId,
	id: RawPduId,
	pdu: &JsonValue,
) -> Result {
	store_pdu(services, room, &event_at(id), id, pdu)?;
	services.db["roomeffectpdu_obligation"].insert(&record_key(id), b"");

	Ok(())
}

async fn step(services: &Services, id: RawPduId) -> Outcome {
	let lane = lane(&record_key(id));

	services
		.obligations
		.step(lane, lane.head())
		.await
		.1
}

fn record_key(id: RawPduId) -> Key { encode(&id, tag::APPSERVICE) }

/// Returns the appservices whose queues hold a row for the event at `id`.
///
/// They come in queue-key order, which is the order of their ids.
async fn queued(services: &Services, id: RawPduId) -> Result<Vec<String>> {
	services.db["servernameevent_data"]
		.raw_keys()
		.ready_try_filter_map(|key| Ok(queued_appservice(key, id)))
		.try_collect()
		.await
}

fn queued_appservice(key: &[u8], id: RawPduId) -> Option<String> {
	key.strip_suffix(id.as_bytes())
		.and_then(|dest| dest.strip_suffix(&[0xFF]))
		.and_then(|dest| dest.strip_prefix(b"+"))
		.and_then(|dest| str_from_bytes(dest).ok())
		.map(ToOwned::to_owned)
}

/// Returns the dispatched appservice wakes, as registration ids and events,
/// sorted.
///
/// Reading drains the sender's channels, so a second call sees only later
/// wakes.
fn dispatched(services: &Services) -> Vec<(String, RawPduId)> {
	services
		.sending
		.take_dispatched()
		.filter_map(|wake| match wake {
			| (Destination::Appservice(id), SendingEvent::Pdu(pdu_id)) => Some((id, pdu_id)),
			| _ => None,
		})
		.sorted_by(|(a, a_id), (b, b_id)| (a, a_id.as_bytes()).cmp(&(b, b_id.as_bytes())))
		.collect()
}

/// Seeds a parked record tagged `tag` for a message in its own room.
///
/// The record is due now, one attempt behind it.
fn park_record(services: &Services, shortroomid: usize, tag: u8) -> Result<RawPduId> {
	let shortroomid = shortroomid.try_into()?;
	let id = normal(shortroomid, retired(services));
	let room = room_at(shortroomid);
	let event = event_at(id);
	let content = json!({"msgtype": "m.text", "body": "parked"});
	let pdu = pdu_json(&event, &room, user_id!("@sent_a:localhost"), "m.room.message", &content);

	store_pdu(services, &room, &event, id, &pdu)?;
	services.db["roomeffectpdu_parked"].insert(&encode(&id, tag), park(0, 1, &[]));

	Ok(id)
}
